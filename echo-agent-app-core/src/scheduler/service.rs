//! 格式 11 的任务控制。
//!
//! 05b：定义、控制修订、启停与退休走 05a 的 `SchedulerRunner::compare_and_apply`
//! 与 `run_once_if_current`（sqlite definitions 模式）。通知绑定仍留在现有 YAML
//! 配置；本文件保留 03d 的暂停、未决检查与显式启用限制——**没有**同库
//! `binding_revision`，复合编辑继续拒绝，不假装原子（见 05b handoff）。
//!
//! 所有管理规则集中在这里；`tools.rs` 只把 `ToolParameters` 转成 typed input
//! 并完成 HITL，`tools/selection.rs` 只负责提问。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail};
use chrono::Utc;
use echo_agent::agent::CancellationToken;
use echo_agent::scheduler::{
    CronTaskEdit, DefinitionChange, DefinitionError, ExpectedDefinition, HostChange,
    SchedulerEditError,
};
use echo_agent::tools::{ToolParameters, ToolResult};
use serde_json::{Map, Value, json};

use super::management::{self, SchedulerTaskView};
use super::notifications::{
    BindingSummary, SchedulerNotificationOutcome, SchedulerNotificationRequest,
    SchedulerNotificationTarget,
};
use super::tools::SchedulerNotificationPort;
use super::tools::schema::{
    CreateInput, PauseInput, ScheduleSpec, SelectorInput, TaskSelector, UpdateInput,
    normalize_schedule, parse_create, parse_pause, parse_selector_input, parse_update,
};
use super::{
    CronTask, CronTaskStatus, SchedulerRunner, is_plugin_monitor_task, set_task_workspace_metadata,
    task_workspace_id,
};
use crate::chat_resources::ChatResources;
use crate::state::AppState;

const CHANGED: &str = "definition_conflict: 任务或控制修订已变更，请重新读取";
const CONFIG_CHANGED: &str = "configuration_conflict: 通知配置已变更，请重新选择";
const UNKNOWN: &str = "commit_outcome_unknown: 写入结果未确认，请读取原任务，勿重复操作";

#[derive(Default)]
pub(crate) struct ScheduleControls {
    active: Mutex<HashSet<String>>,
}

struct WritePermit {
    owner: Arc<ScheduleControls>,
    id: String,
}

impl Drop for WritePermit {
    fn drop(&mut self) {
        if let Ok(mut active) = self.owner.active.lock() {
            active.remove(&self.id);
        }
    }
}

impl WritePermit {
    // 上游 Runner 与配置写入均由原 owner 独立结算。调用方停止观察时不能提前放行同一任务。
    async fn commit<T: Send + 'static>(
        self,
        operation: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, String> {
        tokio::spawn(async move {
            let _permit = self;
            operation.await
        })
        .await
        .map_err(|_| UNKNOWN.to_owned())
    }
}

/// Caller facts extracted by the Agent tool adapter. The service never takes
/// `ToolParameters`/`ChatResources` on its typed entry points.
#[derive(Clone)]
pub struct ScheduleCaller {
    pub workspace_id: String,
    pub cancel: CancellationToken,
    pub notification_source: Option<super::notifications::ChannelNotificationSource>,
    pub human_loop: Option<Arc<dyn echo_agent::human_loop::HumanLoopProvider>>,
}

impl ScheduleCaller {
    pub(crate) fn from_chat_resources(resources: &ChatResources) -> Self {
        Self {
            workspace_id: resources.execution_scope.workspace_id().to_owned(),
            cancel: resources.cancel.clone(),
            notification_source: resources.notification_source.clone(),
            human_loop: resources.human_loop_provider.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskSnapshot {
    pub task: CronTask,
    pub binding: BindingSummary,
}

/// Facts read after an ambiguous submission. It never says whether the write
/// applied beyond what the original identity shows; compare `Moved` with the
/// intended post-state before deciding, and never create a new task id.
#[derive(Clone, Debug)]
pub enum CommitQuery {
    AtExpected(TaskSnapshot),
    Moved(TaskSnapshot),
    Missing,
    Unavailable(String),
}

/// `ScheduleService` 的公开入口：Agent 与桌面命令共用，仅在原调度器上提交
/// 已验证的单项操作。
#[derive(Clone)]
pub struct ScheduleService {
    pub(super) runner: Arc<SchedulerRunner>,
    pub(super) notifications: Arc<dyn SchedulerNotificationPort>,
}

pub(super) fn check_cancel(cancel: &CancellationToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("cancelled: 任务操作已取消".into());
    }
    Ok(())
}

/// 05d：GUI 观察到的原版本必须等于本次 resolve 到的 task 身份；失配零写。
/// Agent 工具传 None（selector 在已捕获工作区内解析，行为不变）。
fn check_expected_version(
    expected: Option<&ExpectedDefinition>,
    task: &CronTask,
) -> Result<(), String> {
    match expected {
        Some(expected) if *expected != ExpectedDefinition::from_task(task) => {
            Err("definition_conflict: 任务或控制修订已变更，请重新读取".into())
        }
        _ => Ok(()),
    }
}

fn unchanged_host(
    _tx: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    _scope: &str,
    _before: Option<&CronTask>,
    _proposed: Option<&CronTask>,
) -> Result<(HostChange, ()), DefinitionError> {
    Ok((HostChange::Unchanged, ()))
}

fn changed_host(
    _tx: &echo_agent::sqlite::rusqlite::Transaction<'_>,
    _scope: &str,
    _before: Option<&CronTask>,
    _proposed: Option<&CronTask>,
) -> Result<(HostChange, ()), DefinitionError> {
    Ok((HostChange::Changed, ()))
}

fn definition_error_message(error: DefinitionError) -> String {
    match &error {
        DefinitionError::Conflict { .. } => format!("definition_conflict: {error}"),
        DefinitionError::NotFound { .. } => format!("not_found: {error}"),
        DefinitionError::Closed => "cancelled: 任务操作已取消".into(),
        DefinitionError::CommitOutcomeUnknown(_) => format!("{UNKNOWN} ({error})"),
        _ => error.to_string(),
    }
}

fn definition_error_to_edit(error: DefinitionError) -> SchedulerEditError {
    match error {
        DefinitionError::InvalidCron => SchedulerEditError::InvalidCron,
        DefinitionError::InvalidTimezone => SchedulerEditError::InvalidTimezone,
        DefinitionError::NotFound { .. } => SchedulerEditError::NotFound,
        DefinitionError::Conflict { .. } => SchedulerEditError::DefinitionConflict,
        DefinitionError::RevisionExhausted { .. } => SchedulerEditError::RevisionExhausted,
        DefinitionError::Closed => SchedulerEditError::Closed,
        DefinitionError::CommitOutcomeUnknown(message) => {
            SchedulerEditError::CommitOutcomeUnknown(echo_agent::error::ReactError::Other(message))
        }
        other => SchedulerEditError::NotCommitted(echo_agent::error::ReactError::Other(
            other.to_string(),
        )),
    }
}

fn edit_not_committed(reason: impl std::fmt::Display) -> SchedulerEditError {
    SchedulerEditError::NotCommitted(echo_agent::error::ReactError::Other(reason.to_string()))
}

impl ScheduleService {
    pub(crate) fn new(
        runner: Arc<SchedulerRunner>,
        notifications: Arc<dyn SchedulerNotificationPort>,
    ) -> Self {
        Self {
            runner,
            notifications,
        }
    }

    pub fn for_app(state: &Arc<AppState>) -> Result<Self, String> {
        let runner = state.scheduler.runner.clone().ok_or("调度器不可用")?;
        Ok(Self::new(runner, Arc::new(Arc::downgrade(state))))
    }

    fn permit(&self, task: &CronTask) -> Result<WritePermit, String> {
        if is_plugin_monitor_task(task)
            || task.id.trim().is_empty()
            || task
                .metadata
                .as_ref()
                .is_some_and(|value| !value.is_object())
        {
            return Err("not_manageable: 不能通过普通任务操作插件监控或无效任务".into());
        }
        let owner = self
            .notifications
            .controls(&self.runner, &task_workspace_id(task)?)?;
        let id = task.id.clone();
        if !owner
            .active
            .lock()
            .map_err(|_| "调度控制不可用")?
            .insert(id.clone())
        {
            return Err("control_conflict: 同一任务正在变更，请稍后重新读取".into());
        }
        Ok(WritePermit { owner, id })
    }

    async fn current(&self, expected: &CronTask) -> Result<CronTask, String> {
        let task = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == expected.id)
            .ok_or("not_found: 任务不存在或调度器不可用")?;
        if is_plugin_monitor_task(&task)
            || task.definition_id != expected.definition_id
            || (task.definition_id.is_empty() && task.created_at != expected.created_at)
            || task.control_revision != expected.control_revision
            || task.status != expected.status
            || task_workspace_id(&task)? != task_workspace_id(expected)?
        {
            return Err(CHANGED.into());
        }
        Ok(task)
    }

    async fn verify_destination(&self, task: &CronTask) -> Result<(), String> {
        let revision = self.notifications.revision()?;
        self.notifications
            .describe(&task.id, &task.definition_id)
            .await?
            .ok_or("请先配置并验证 IM 通知目的地")?;
        if self.notifications.revision()? != revision {
            return Err(CONFIG_CHANGED.into());
        }
        Ok(())
    }

    pub(super) async fn task_by_id(&self, id: &str) -> anyhow::Result<CronTask> {
        self.runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == id)
            .ok_or_else(|| anyhow!("scheduled task '{id}' no longer exists"))
    }

    async fn resolve_task(
        &self,
        selector: &TaskSelector,
        workspace: &str,
    ) -> anyhow::Result<CronTask> {
        let tasks = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| {
                !is_plugin_monitor_task(task) && task_workspace_id(task).as_deref() == Ok(workspace)
            })
            .collect::<Vec<_>>();
        match selector {
            TaskSelector::Id(id) => tasks
                .into_iter()
                .find(|task| task.id == *id)
                .ok_or_else(|| anyhow!("scheduled task '{id}' no longer exists")),
            TaskSelector::Name(name) => {
                let matches = tasks
                    .into_iter()
                    .filter(|task| task.name == *name)
                    .collect::<Vec<_>>();
                if matches.len() == 1 {
                    return matches
                        .into_iter()
                        .next()
                        .ok_or_else(|| anyhow!("scheduled task '{name}' is unavailable"));
                }
                if matches.is_empty() {
                    bail!("no scheduled task is named '{name}'");
                }
                let ids = matches
                    .iter()
                    .map(|task| task.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("multiple scheduled tasks are named '{name}' ({ids}); use the task id")
            }
        }
    }

    // ── 05a definition-change writes ───────────────────────────────────────

    async fn persist_create(
        &self,
        task: CronTask,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let change = DefinitionChange::Create(task.clone());
        match self
            .runner
            .compare_and_apply::<(), _>(change, cancel.clone(), unchanged_host)
            .await
        {
            Ok(_) => Ok(()),
            // 旧构造器（嵌入/旧测试）仍保留原写入口；生产由 I 接 sqlite definitions 模式。
            Err(DefinitionError::Unsupported) => self
                .runner
                .add_task(task)
                .await
                .map_err(|error| format!("create scheduled task: {error}")),
            Err(error) => Err(definition_error_message(error)),
        }
    }

    /// Update one observed definition through 05a's compare_and_apply. On old
    /// constructors (no authoritative row mode) it keeps the 03d entry point so
    /// embeddings/tests do not break; production never takes that branch.
    async fn apply_edit_checked(
        &self,
        task: CronTask,
        edit: CronTaskEdit,
        cancel: &CancellationToken,
    ) -> Result<CronTask, SchedulerEditError> {
        check_cancel(cancel).map_err(|_| SchedulerEditError::Closed)?;
        let legacy_edit = edit.clone();
        let change = DefinitionChange::Update {
            expected: ExpectedDefinition::from_task(&task),
            edit: Some(edit),
            status: None,
        };
        match self
            .runner
            .compare_and_apply::<(), _>(change, cancel.clone(), unchanged_host)
            .await
        {
            Ok(receipt) => Ok(receipt.current.unwrap_or(task)),
            Err(DefinitionError::Unsupported) => self.runner.edit_task(task, legacy_edit).await,
            Err(error) => Err(definition_error_to_edit(error)),
        }
    }

    async fn write_status(
        &self,
        task: CronTask,
        status: CronTaskStatus,
        cancel: &CancellationToken,
    ) -> Result<CronTask, String> {
        check_cancel(cancel)?;
        let change = DefinitionChange::Update {
            expected: ExpectedDefinition::from_task(&task),
            edit: None,
            status: Some(status),
        };
        match self
            .runner
            .compare_and_apply::<(), _>(change, cancel.clone(), unchanged_host)
            .await
        {
            Ok(receipt) => Ok(receipt.current.unwrap_or(task)),
            Err(DefinitionError::Unsupported) => {
                if !self
                    .runner
                    .set_status(&task.id, status)
                    .await
                    .map_err(|error| format!("{UNKNOWN} ({error})"))?
                {
                    return Err(CHANGED.into());
                }
                self.task_by_id(&task.id)
                    .await
                    .map_err(|error| error.to_string())
            }
            Err(error) => Err(definition_error_message(error)),
        }
    }

    /// Format 11 cannot commit a YAML binding change together with the
    /// definition. To invalidate a stale resume request before rebinding an
    /// already disabled task, declare a host-only change: 05a bumps
    /// control_revision without changing the definition generation. This is a
    /// version bump only; it is NOT a same-transaction binding write.
    async fn advance_control_for_binding(
        &self,
        task: CronTask,
        cancel: &CancellationToken,
    ) -> Result<CronTask, String> {
        check_cancel(cancel)?;
        let change = DefinitionChange::Update {
            expected: ExpectedDefinition::from_task(&task),
            edit: None,
            status: None,
        };
        match self
            .runner
            .compare_and_apply::<(), _>(change, cancel.clone(), changed_host)
            .await
        {
            Ok(receipt) => Ok(receipt.current.unwrap_or(task)),
            Err(DefinitionError::Unsupported) => {
                let status = task.status;
                if !self
                    .runner
                    .set_status(&task.id, status)
                    .await
                    .map_err(|error| format!("{UNKNOWN} ({error})"))?
                {
                    return Err(CHANGED.into());
                }
                self.task_by_id(&task.id)
                    .await
                    .map_err(|error| error.to_string())
            }
            Err(error) => Err(definition_error_message(error)),
        }
    }

    async fn persist_retire(
        &self,
        task: CronTask,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        check_cancel(cancel)?;
        let change = DefinitionChange::Retire(ExpectedDefinition::from_task(&task));
        match self
            .runner
            .compare_and_apply::<(), _>(change, cancel.clone(), unchanged_host)
            .await
        {
            Ok(_) => Ok(()),
            Err(DefinitionError::Unsupported) => {
                if !self
                    .runner
                    .remove_task_exact(&task.id)
                    .await
                    .map_err(|error| format!("{UNKNOWN} ({error})"))?
                {
                    return Err(CHANGED.into());
                }
                Ok(())
            }
            Err(error) => Err(definition_error_message(error)),
        }
    }

    // ── 03d public API (kept as compatibility wrappers for U/05d) ──────────

    /// 桌面编辑不得覆盖内部 metadata。工具只在更换时间输入时替换 schedule_kind。
    pub async fn edit_definition(
        &self,
        expected: &CronTask,
        edit: CronTaskEdit,
    ) -> Result<CronTask, SchedulerEditError> {
        if edit.metadata.is_some() {
            return Err(SchedulerEditError::DefinitionConflict);
        }
        self.edit_checked(expected, edit, &CancellationToken::new())
            .await
    }

    pub(super) async fn edit_checked(
        &self,
        expected: &CronTask,
        edit: CronTaskEdit,
        cancel: &CancellationToken,
    ) -> Result<CronTask, SchedulerEditError> {
        let permit = self.permit(expected).map_err(edit_not_committed)?;
        let task = self
            .current(expected)
            .await
            .map_err(|_| SchedulerEditError::DefinitionConflict)?;
        if task.status == CronTaskStatus::Enabled {
            self.verify_destination(&task)
                .await
                .map_err(edit_not_committed)?;
        }
        let service = self.clone();
        let cancel = cancel.clone();
        permit
            .commit(async move {
                check_cancel(&cancel).map_err(|_| SchedulerEditError::Closed)?;
                service.apply_edit_checked(task, edit, &cancel).await
            })
            .await
            .map_err(|error| {
                SchedulerEditError::CommitOutcomeUnknown(echo_agent::error::ReactError::Other(
                    error,
                ))
            })?
    }

    pub async fn set_enabled(
        &self,
        expected: &CronTask,
        enabled: bool,
    ) -> Result<CronTask, String> {
        self.set_enabled_checked(expected, enabled, &CancellationToken::new())
            .await
    }

    pub(super) async fn set_enabled_checked(
        &self,
        expected: &CronTask,
        enabled: bool,
        cancel: &CancellationToken,
    ) -> Result<CronTask, String> {
        let permit = self.permit(expected)?;
        let task = self.current(expected).await?;
        check_cancel(cancel)?;
        if enabled {
            self.verify_destination(&task).await?;
            if task.next_run().is_none() {
                return Err("该计划已到期，请先更新执行时间".into());
            }
        }
        let status = if enabled {
            CronTaskStatus::Enabled
        } else {
            CronTaskStatus::Disabled
        };
        if task.status == status {
            return Ok(task);
        }
        let service = self.clone();
        let cancel = cancel.clone();
        permit
            .commit(async move {
                check_cancel(&cancel)?;
                service.write_status(task, status, &cancel).await
            })
            .await?
    }

    pub async fn remove_definition(&self, expected: &CronTask) -> Result<(), String> {
        self.remove_checked(expected, &CancellationToken::new())
            .await
    }

    pub(super) async fn remove_checked(
        &self,
        expected: &CronTask,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let permit = self.permit(expected)?;
        let task = self.current(expected).await?;
        let service = self.clone();
        let cancel = cancel.clone();
        permit
            .commit(async move {
                check_cancel(&cancel)?;
                service.persist_retire(task, &cancel).await
            })
            .await?
    }

    /// 只校验调用资格。原 runner 在自己的锁内检查启用状态并分配 occurrence。
    /// 05b：真正的版本闸门由 `run_now` 的 `run_once_if_current` 完成；本方法
    /// 仅为 05d 切换前的旧 Tauri 调用保留。
    pub async fn check_manual(&self, expected: &CronTask) -> Result<(), String> {
        let _permit = self.permit(expected)?;
        let task = self.current(expected).await?;
        self.verify_destination(&task).await
    }

    /// 旧 AppState 接口没有控制修订。保留原定义与已观察的配置版本，禁止跨任务复用。
    pub async fn configure_legacy_notification(
        &self,
        request: SchedulerNotificationRequest,
    ) -> Result<SchedulerNotificationOutcome, String> {
        let task = self
            .task_by_id(&request.task_id)
            .await
            .map_err(|e| e.to_string())?;
        self.configure_notification(&task, request).await
    }

    pub async fn configure_notification(
        &self,
        expected: &CronTask,
        request: SchedulerNotificationRequest,
    ) -> Result<SchedulerNotificationOutcome, String> {
        self.bind_checked(expected, request, false, &CancellationToken::new())
            .await
    }

    pub async fn configure_created(
        &self,
        stored: &CronTask,
        request: SchedulerNotificationRequest,
    ) -> Result<SchedulerNotificationOutcome, String> {
        self.bind_checked(stored, request, true, &CancellationToken::new())
            .await
    }

    pub(super) async fn bind_checked(
        &self,
        expected: &CronTask,
        request: SchedulerNotificationRequest,
        created: bool,
        cancel: &CancellationToken,
    ) -> Result<SchedulerNotificationOutcome, String> {
        let permit = self.permit(expected)?;
        let task = self.current(expected).await?;
        let clear = request.target == SchedulerNotificationTarget::None;
        if task.definition_id.trim().is_empty()
            || (clear && (request.source.is_some() || request.wecom_target.is_some()))
            || task.id != request.task_id
            || task.definition_id != request.definition_id
            || task_workspace_id(&task)? != request.workspace_id
            || request
                .source
                .as_ref()
                .is_some_and(|s| s.workspace_id != request.workspace_id)
            || (created
                && (clear || task.control_revision != 0 || task.status != CronTaskStatus::Disabled))
        {
            return Err(CHANGED.into());
        }
        if !clear && task.status != CronTaskStatus::Disabled {
            return Err("pause_required: 请先明确暂停任务，再更换接收人，确认后手动启用".into());
        }
        let revision = request.expected_revision.clone().ok_or(CONFIG_CHANGED)?;
        if self.notifications.revision()? != revision {
            return Err(CONFIG_CHANGED.into());
        }
        let service = self.clone();
        let cancel = cancel.clone();
        permit
            .commit(async move {
                check_cancel(&cancel)?;
                // 显式解除允许先暂停。原本已暂停的任务先推进控制修订并查未决触发，
                // 拒绝时不推进修订。格式 11 下改绑仍是分步：暂停 → 清/改 YAML
                // → 重新验证 → 显式启用；这里不承诺同库原子提交。
                let needs_pause = task.status == CronTaskStatus::Enabled;
                let mut paused = if needs_pause {
                    service
                        .write_status(task, CronTaskStatus::Disabled, &cancel)
                        .await?
                } else {
                    task
                };
                service.require_quiescent(&paused.id).await?;
                service.current(&paused).await?;
                if service.notifications.revision()? != revision {
                    return Err(CONFIG_CHANGED.into());
                }
                check_cancel(&cancel)?;
                if !needs_pause {
                    // 绑定没有持久独立修订。写前让旧启用/恢复请求失效：
                    // 用 05a host-only 变化只推进 control_revision，不换定义代次。
                    paused = service.advance_control_for_binding(paused, &cancel).await?;
                    check_cancel(&cancel)?;
                }
                let outcome = service
                    .notifications
                    .configure(request)
                    .await
                    .map_err(|e| {
                        format!("通知写入未确认，任务已暂停。请读取原任务和配置，勿重复提交 ({e})")
                    })?;
                if created && outcome.enabled {
                    service.current(&paused).await?;
                    check_cancel(&cancel)?;
                    let published = service.notifications.revision()?;
                    if outcome.configuration_revision.as_deref() != Some(published.as_str()) {
                        return Err(CONFIG_CHANGED.into());
                    }
                    if paused.next_run().is_none() {
                        return Err("任务已保存但执行时间已过期，请修改后再启用".into());
                    }
                    service
                        .write_status(paused, CronTaskStatus::Enabled, &cancel)
                        .await?;
                }
                Ok(outcome)
            })
            .await?
    }

    async fn require_quiescent(&self, id: &str) -> Result<(), String> {
        // 11 没有独立的持久绑定版本。暂停阻止新准入，未决记录覆盖所有旧代次。
        // 扫描触顶不能用一页证明没有其他记录，拒绝当前操作且不等待回调。
        const LIMIT: usize = 256;
        let store = self.runner.schedule_store();
        let pending = tokio::task::spawn_blocking(move || store.unsettled_occurrences(LIMIT))
            .await
            .map_err(|_| "无法确认未决触发，任务保持暂停")?
            .map_err(|_| "无法读取未决触发，任务保持暂停")?;
        if pending.len() >= LIMIT || pending.iter().any(|row| row.schedule_id == id) {
            return Err(
                "occurrence_pending: 无法排除尚未结束的触发，保留原绑定和暂停状态，请稍后核对"
                    .into(),
            );
        }
        Ok(())
    }

    // ── 05b typed management entry points (tools call these) ───────────────

    fn notification_request(
        &self,
        task: &CronTask,
        caller: &ScheduleCaller,
        destination: super::tools::selection::Destination,
        observed_revision: String,
    ) -> anyhow::Result<SchedulerNotificationRequest> {
        if task.definition_id.trim().is_empty() {
            bail!("scheduled task has no current definition identity");
        }
        let workspace_id = caller.workspace_id.clone();
        let current = task_workspace_id(task).map_err(anyhow::Error::msg)?;
        if current != workspace_id {
            bail!(
                "scheduled task belongs to workspace '{current}', not the current workspace '{workspace_id}'"
            );
        }
        if destination
            .revision
            .as_ref()
            .is_some_and(|r| r != &observed_revision)
        {
            bail!("configuration_conflict: 通知配置已变更，请重新选择")
        }
        Ok(SchedulerNotificationRequest {
            task_id: task.id.clone(),
            definition_id: task.definition_id.clone(),
            workspace_id,
            expected_revision: Some(observed_revision),
            target: destination.target,
            source: destination.source,
            wecom_target: None,
        })
    }

    pub async fn create_schedule(
        &self,
        input: CreateInput,
        caller: &ScheduleCaller,
    ) -> anyhow::Result<ToolResult> {
        let timezone = input
            .timezone
            .clone()
            .unwrap_or_else(|| "local".to_string());
        let preview = normalize_schedule(&input.spec, &timezone, Utc::now())?;
        let mut task = CronTask::new(&input.name, &preview.cron_expr, &input.prompt);
        task.timezone = preview.timezone.clone();
        task.status = CronTaskStatus::Disabled;
        let workspace_id = caller.workspace_id.clone();
        set_task_workspace_metadata(&mut task, &workspace_id).map_err(anyhow::Error::msg)?;
        set_schedule_kind(&mut task, preview.kind.as_str())?;
        let observed = self.notifications.revision().map_err(anyhow::Error::msg)?;
        let selection = Box::pin(self.resolve_destination(
            &task,
            caller,
            input.notify_recipient.as_deref(),
            input.notify_group,
            input.notify,
        ))
        .await;
        check_cancel(&caller.cancel).map_err(anyhow::Error::msg)?;
        self.notifications
            .controls(&self.runner, &workspace_id)
            .map_err(anyhow::Error::msg)?;
        // HITL 可能耗时；写前按同一 preview 规则重新确认计划仍可表示且有未来。
        let refreshed = normalize_schedule(&input.spec, &timezone, Utc::now())?;
        task.cron_expr = refreshed.cron_expr;
        task.timezone = refreshed.timezone;
        let task_id = task.id.clone();
        check_cancel(&caller.cancel).map_err(anyhow::Error::msg)?;
        self.persist_create(task, &caller.cancel)
            .await
            .map_err(|error| {
                anyhow!("create scheduled task '{task_id}' unconfirmed, read before retry: {error}")
            })?;
        let stored = self.task_by_id(&task_id).await?;
        let destination = match selection {
            Ok(destination) if destination.target != SchedulerNotificationTarget::None => {
                destination
            }
            other => {
                let reason = other
                    .err()
                    .unwrap_or_else(|| "已选择稍后手动设置通知".into());
                return Ok(tool_task_result(
                    &stored,
                    None,
                    Some(reason),
                    "任务已保存，尚未启用。请在设置 → 定时任务中选择通知渠道和接收人，再启用任务。不要重建任务或自行选择接收人。",
                ));
            }
        };
        let request = match self.notification_request(&stored, caller, destination, observed) {
            Ok(request) => request,
            Err(error) => {
                return Ok(tool_task_result(
                    &self.task_by_id(&task_id).await?,
                    None,
                    Some(error.to_string()),
                    "任务已创建但保持未启用：无法解析通知目的地。",
                ));
            }
        };
        let (notification_value, notification_error) = match self
            .bind_checked(&stored, request, true, &caller.cancel)
            .await
        {
            Ok(outcome) if outcome.enabled => (Some(outcome), None),
            Ok(outcome) => (Some(outcome), Some("通知目标不可用，任务未启用".into())),
            Err(error) => (None, Some(error)),
        };
        let current = self.task_by_id(&task_id).await?;
        let message = if notification_error.is_none() {
            "任务已创建并启用，已绑定 IM 通知。"
        } else {
            "任务已创建，请核对任务和通知状态，勿重复创建。"
        };
        Ok(tool_task_result(
            &current,
            notification_value,
            notification_error,
            message,
        ))
    }

    pub async fn update_schedule(
        &self,
        input: UpdateInput,
        caller: &ScheduleCaller,
    ) -> anyhow::Result<ToolResult> {
        let task = self
            .resolve_task(&input.selector, &caller.workspace_id)
            .await?;
        check_expected_version(input.expected.as_ref(), &task).map_err(anyhow::Error::msg)?;
        let spec = input.spec.clone();
        let notify = input.notify.clone();
        let schedule_changed = spec.is_some();
        let timezone_changed = input
            .timezone
            .as_deref()
            .is_some_and(|timezone| timezone != task.timezone);
        let edit = if input.name.is_some()
            || input.prompt.is_some()
            || schedule_changed
            || timezone_changed
        {
            let next_name = input.name.clone().unwrap_or_else(|| task.name.clone());
            let next_prompt = input.prompt.clone().unwrap_or_else(|| task.prompt.clone());
            let requested_timezone = input
                .timezone
                .clone()
                .unwrap_or_else(|| task.timezone.clone());
            let (next_cron, next_timezone, kind) = match &spec {
                Some(spec) => {
                    let preview = normalize_schedule(spec, &requested_timezone, Utc::now())?;
                    (
                        preview.cron_expr.clone(),
                        preview.timezone.clone(),
                        Some(preview.kind.as_str()),
                    )
                }
                None if timezone_changed => {
                    // timezone-only edit: same expression must stay valid in the new zone.
                    let preview = normalize_schedule(
                        &ScheduleSpec::Cron(task.cron_expr.clone()),
                        &requested_timezone,
                        Utc::now(),
                    )?;
                    (task.cron_expr.clone(), preview.timezone.clone(), None)
                }
                // 05d: name/prompt-only edit must not re-normalize an expired
                // one-off expression (preview would return Expired and block
                // saving unrelated fields). Keep cron/timezone verbatim.
                None => (task.cron_expr.clone(), task.timezone.clone(), None),
            };
            let metadata = if schedule_changed {
                let mut metadata = task
                    .metadata
                    .clone()
                    .map(|value| match value {
                        Value::Object(map) => Ok(map),
                        _ => Err(anyhow!("scheduled task metadata must be a JSON object")),
                    })
                    .transpose()?
                    .unwrap_or_else(Map::new);
                metadata.insert(
                    "schedule_kind".to_string(),
                    Value::String(kind.unwrap_or("cron").to_string()),
                );
                Some(Value::Object(metadata))
            } else {
                None
            };
            let edit = CronTaskEdit {
                name: next_name,
                cron_expr: next_cron,
                prompt: next_prompt,
                timezone: Some(next_timezone),
                metadata,
            };
            let changed = edit.name != task.name
                || edit.prompt != task.prompt
                || edit.cron_expr != task.cron_expr
                || edit
                    .timezone
                    .as_ref()
                    .is_some_and(|tz| tz != &task.timezone)
                || edit
                    .metadata
                    .as_ref()
                    .is_some_and(|meta| Some(meta) != task.metadata.as_ref());
            changed.then_some(edit)
        } else {
            None
        };
        if edit.is_some() && notify.is_some() {
            bail!(
                "non_atomic_update: 格式 11 不能同时提交定义与通知变更。请由用户确认后分步暂停、解除旧绑定、修改任务、设置新目标，最后显式启用。"
            );
        }
        if let Some(edit) = edit {
            let updated = match self.edit_checked(&task, edit, &caller.cancel).await {
                Ok(updated) => updated,
                Err(error) => return Err(self.resolve_edit_error(&task, error).await),
            };
            return Ok(tool_task_result(&updated, None, None, "定时任务已更新。"));
        }
        let Some(target) = notify else {
            return Ok(tool_task_result(&task, None, None, "定时任务未发生变化。"));
        };
        let observed = self.notifications.revision().map_err(anyhow::Error::msg)?;
        let selected = Box::pin(self.resolve_destination(
            &task,
            caller,
            input.notify_recipient.as_deref(),
            input.notify_group,
            Some(target),
        ))
        .await;
        check_cancel(&caller.cancel).map_err(anyhow::Error::msg)?;
        let destination = match selected {
            Ok(destination) => destination,
            Err(error) => {
                return Ok(tool_task_result(
                    &task,
                    None,
                    Some(error),
                    "接收人未确认，未修改原计划和通知。",
                ));
            }
        };
        let request = self.notification_request(&task, caller, destination, observed)?;
        let receipt = self
            .bind_checked(&task, request, false, &caller.cancel)
            .await
            .map_err(anyhow::Error::msg)?;
        let current = self.task_by_id(&task.id).await?;
        Ok(tool_task_result(
            &current,
            Some(receipt),
            None,
            "通知已更新，任务保持暂停。",
        ))
    }

    pub async fn set_paused(
        &self,
        input: PauseInput,
        caller: &ScheduleCaller,
    ) -> anyhow::Result<ToolResult> {
        let task = self
            .resolve_task(&input.selector, &caller.workspace_id)
            .await?;
        check_expected_version(input.expected.as_ref(), &task).map_err(anyhow::Error::msg)?;
        let current = self
            .set_enabled_checked(&task, !input.paused, &caller.cancel)
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(tool_task_result(
            &current,
            None,
            None,
            if input.paused {
                "定时任务已暂停。"
            } else {
                "定时任务已恢复。"
            },
        ))
    }

    pub async fn delete_schedule(
        &self,
        input: SelectorInput,
        caller: &ScheduleCaller,
    ) -> anyhow::Result<ToolResult> {
        let task = self
            .resolve_task(&input.selector, &caller.workspace_id)
            .await?;
        check_expected_version(input.expected.as_ref(), &task).map_err(anyhow::Error::msg)?;
        self.remove_checked(&task, &caller.cancel)
            .await
            .map_err(anyhow::Error::msg)?;
        Ok(ToolResult::success_json(json!({
            "deleted": true,
            "task_id": task.id,
            "message": "定时任务已删除。",
        })))
    }

    pub async fn run_schedule(
        &self,
        input: SelectorInput,
        caller: &ScheduleCaller,
    ) -> anyhow::Result<ToolResult> {
        let task = self
            .resolve_task(&input.selector, &caller.workspace_id)
            .await?;
        check_expected_version(input.expected.as_ref(), &task).map_err(anyhow::Error::msg)?;
        self.check_manual(&task).await.map_err(anyhow::Error::msg)?;
        check_cancel(&caller.cancel).map_err(anyhow::Error::msg)?;
        // 05a: the version check happens inside control_lock with the admission,
        // not before it. A stale caller gets DefinitionConflict with zero side effects.
        let result = self
            .runner
            .run_once_if_current(ExpectedDefinition::from_task(&task))
            .await;
        let view = management::manual_receipt_view(result);
        Ok(ToolResult::success_json(json!({
            "task_id": task.id,
            "receipt": view,
        })))
    }

    pub async fn list_schedules(&self, caller: &ScheduleCaller) -> anyhow::Result<ToolResult> {
        let tasks = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| {
                !is_plugin_monitor_task(task)
                    && task_workspace_id(task).as_deref() == Ok(caller.workspace_id.as_str())
            })
            .collect::<Vec<_>>();
        let summaries = self.notifications.binding_summaries(&tasks).await;
        let now = Utc::now();
        let mut items = Vec::with_capacity(tasks.len());
        for (task, summary) in tasks.iter().zip(summaries) {
            let view = management::task_view(task, now);
            items.push(task_brief(&view, &summary));
        }
        let value = json!({
            "now_local": chrono::Local::now().to_rfc3339(),
            "workspace_id": caller.workspace_id,
            "tasks": items,
            "note": "应用退出、关机或休眠期间错过的触发不会补执行；任务只在 Echo 运行时执行。",
        });
        Ok(ToolResult::success_json(value))
    }

    /// 05d：授权 GUI 的跨工作区列表。普通任务（不含插件监控）一次 `list_tasks`
    /// + 一次批量绑定摘要；不逐任务 describe/list_tasks。只读。
    pub async fn list_task_snapshots(&self) -> Vec<TaskSnapshot> {
        let tasks = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .filter(|task| !is_plugin_monitor_task(task))
            .collect::<Vec<_>>();
        let summaries = self.notifications.binding_summaries(&tasks).await;
        tasks
            .into_iter()
            .zip(summaries)
            .map(|(task, binding)| TaskSnapshot { task, binding })
            .collect()
    }

    // ── 05b precise read / ambiguous-submission query ──────────────────────

    pub async fn read_snapshot(&self, task_id: &str) -> Result<Option<TaskSnapshot>, String> {
        let Some(task) = self
            .runner
            .list_tasks()
            .await
            .into_iter()
            .find(|task| task.id == task_id)
        else {
            return Ok(None);
        };
        let mut summaries = self
            .notifications
            .binding_summaries(std::slice::from_ref(&task))
            .await;
        let binding = summaries.pop().unwrap_or_default();
        Ok(Some(TaskSnapshot { task, binding }))
    }

    // 重新读取只报告当前版本，版本移动并不能证明究竟是谁完成了写入。
    pub(super) async fn resolve_edit_error(
        &self,
        original: &CronTask,
        error: SchedulerEditError,
    ) -> anyhow::Error {
        if !matches!(
            error,
            SchedulerEditError::CommitOutcomeUnknown(_)
                | SchedulerEditError::AuthorityUnavailable(_)
        ) {
            return edit_error(error);
        }
        let observed = match self.query_commit(original).await {
            CommitQuery::AtExpected(_) => "当前仍为原版本",
            CommitQuery::Moved(_) => "原任务版本已变化",
            CommitQuery::Missing => "未找到原任务",
            CommitQuery::Unavailable(_) => "暂时无法核实原任务",
        };
        anyhow!("{UNKNOWN}。{observed}")
    }

    /// After an ambiguous write or a client cancellation at commit boundary,
    /// reload the definition authority and report the facts at the original
    /// task id. Read-only: it never retries the write, never builds a new task.
    pub async fn query_commit(&self, expected: &CronTask) -> CommitQuery {
        if let Err(error) = self.runner.reload().await {
            return CommitQuery::Unavailable(format!("reload definition authority: {error}"));
        }
        match self.read_snapshot(&expected.id).await {
            Err(error) => CommitQuery::Unavailable(error),
            Ok(None) => CommitQuery::Missing,
            Ok(Some(snapshot)) => {
                if is_plugin_monitor_task(&snapshot.task)
                    || !matches!((task_workspace_id(expected), task_workspace_id(&snapshot.task)),(Ok(a),Ok(b)) if a==b)
                {
                    return CommitQuery::Unavailable("任务作用域已变化".into());
                }
                let unchanged = snapshot.task.definition_id == expected.definition_id
                    && snapshot.task.control_revision == expected.control_revision
                    && snapshot.task.status == expected.status;
                if unchanged {
                    CommitQuery::AtExpected(snapshot)
                } else {
                    CommitQuery::Moved(snapshot)
                }
            }
        }
    }

    // ── compatibility adapters: ToolParameters + ChatResources ─────────────
    // Old 03d tool tests and any remaining callers keep these; the six Agent
    // tools now parse in `tools/schema.rs` and call the typed methods above.

    #[allow(dead_code)]
    pub(crate) async fn create(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> anyhow::Result<ToolResult> {
        let input = parse_create(&params)?;
        let caller = ScheduleCaller::from_chat_resources(resources);
        self.create_schedule(input, &caller).await
    }

    #[allow(dead_code)]
    pub(crate) async fn update(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> anyhow::Result<ToolResult> {
        let input = parse_update(&params)?;
        let caller = ScheduleCaller::from_chat_resources(resources);
        self.update_schedule(input, &caller).await
    }

    #[allow(dead_code)]
    pub(crate) async fn pause(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> anyhow::Result<ToolResult> {
        let input = parse_pause(&params)?;
        let caller = ScheduleCaller::from_chat_resources(resources);
        self.set_paused(input, &caller).await
    }

    #[allow(dead_code)]
    pub(crate) async fn delete(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> anyhow::Result<ToolResult> {
        let input = parse_selector_input(&params)?;
        let caller = ScheduleCaller::from_chat_resources(resources);
        self.delete_schedule(input, &caller).await
    }

    #[allow(dead_code)]
    pub(crate) async fn run(
        &self,
        params: ToolParameters,
        resources: &ChatResources,
    ) -> anyhow::Result<ToolResult> {
        let input = parse_selector_input(&params)?;
        let caller = ScheduleCaller::from_chat_resources(resources);
        self.run_schedule(input, &caller).await
    }

    #[allow(dead_code)]
    pub(crate) async fn list(&self, resources: &ChatResources) -> anyhow::Result<ToolResult> {
        let caller = ScheduleCaller::from_chat_resources(resources);
        self.list_schedules(&caller).await
    }
}

fn schedule_kind_map(task: &CronTask) -> Option<String> {
    task.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("schedule_kind"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn set_schedule_kind(task: &mut CronTask, kind: &str) -> anyhow::Result<()> {
    let mut metadata = match task.metadata.take() {
        None => Map::new(),
        Some(Value::Object(metadata)) => metadata,
        Some(_) => bail!("scheduled task metadata must be a JSON object"),
    };
    metadata.insert("schedule_kind".to_string(), Value::String(kind.to_string()));
    task.metadata = Some(Value::Object(metadata));
    Ok(())
}

fn edit_error(error: SchedulerEditError) -> anyhow::Error {
    match error {
        SchedulerEditError::InvalidCron => anyhow!("invalid cron expression"),
        SchedulerEditError::NotFound => anyhow!("scheduled task no longer exists"),
        SchedulerEditError::DefinitionConflict => {
            anyhow!(
                "definition_conflict: scheduled task changed; read the original task before further changes"
            )
        }
        other => anyhow!("update scheduled task: {other}"),
    }
}

fn tool_task_result(
    task: &CronTask,
    notification: Option<SchedulerNotificationOutcome>,
    notification_error: Option<String>,
    message: &str,
) -> ToolResult {
    let view = management::task_view(task, Utc::now());
    let notification = notification.map(|outcome| {
        json!({
            "enabled": outcome.enabled,
            "channel": outcome.channel,
            "description": outcome.description,
        })
    });
    let notification_description = notification
        .as_ref()
        .and_then(|value| value.get("description"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let summary = match (&notification_description, &notification_error) {
        (Some(description), _) => BindingSummary::bound(description.clone()),
        (None, Some(error)) => BindingSummary::invalid(error.clone(), None),
        (None, None) => BindingSummary::unbound(),
    };
    let task = task_brief(&view, &summary);
    let mut value = json!({
        "task": task,
        "notification": notification,
        "message": message,
    });
    if let Some(error) = notification_error {
        value["notification_error"] = json!(error);
    }
    ToolResult::success_json(value)
}

fn task_brief(view: &SchedulerTaskView, binding: &BindingSummary) -> Value {
    let prompt: String = view.task.prompt.chars().take(500).collect();
    let last_result: Option<String> = view
        .task
        .last_result
        .as_deref()
        .map(|value| value.chars().take(500).collect());
    json!({
        "id": view.task.id,
        "name": view.task.name,
        "status": view.task.status,
        "cron_expr": view.task.cron_expr,
        "schedule_kind": schedule_kind_map(&view.task),
        "timezone": view.task.timezone,
        "timezone_label": view.timezone_label,
        "next_run": view.next_run,
        "next_run_local": view.next_run_local,
        "workspace_id": view.workspace_id,
        "notification": binding.description,
        "binding": binding.as_json(),
        "prompt_preview": prompt,
        "last_run_at": view.task.last_run_at,
        "last_result_preview": last_result,
    })
}

// ── 05b: plugin monitor definitions (never exposed to Agent/GUI) ────────────
//
// `plugin_runtime` creates/removes plugin-owned monitor definitions. They use
// the same compare_and_apply authority as user tasks, but bypass the ordinary
// management surface (which hides/rejects `plugin-*` ids). Host snapshots for
// plugins are the explicit `kind: none` value; no notification binding is
// required. Old constructors keep the legacy add/remove entry points.

/// Create or replace-by-rollback one plugin monitor definition.
pub(crate) async fn apply_plugin_monitor_create(
    runner: &Arc<SchedulerRunner>,
    task: CronTask,
) -> Result<(), String> {
    let change = DefinitionChange::Create(task.clone());
    match runner
        .compare_and_apply::<(), _>(change, CancellationToken::new(), unchanged_host)
        .await
    {
        Ok(_) => Ok(()),
        Err(DefinitionError::Unsupported) => runner
            .add_task(task)
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(definition_error_message(error)),
    }
}

/// Retire one plugin monitor definition. Returns `false` when it no longer
/// exists (matching the old `remove_task_exact` bool shape).
pub(crate) async fn apply_plugin_monitor_retire(
    runner: &Arc<SchedulerRunner>,
    task_id: &str,
) -> Result<bool, String> {
    let Some(task) = runner
        .list_tasks()
        .await
        .into_iter()
        .find(|task| task.id == task_id)
    else {
        return Ok(false);
    };
    let change = DefinitionChange::Retire(ExpectedDefinition::from_task(&task));
    match runner
        .compare_and_apply::<(), _>(change, CancellationToken::new(), unchanged_host)
        .await
    {
        Ok(_) => Ok(true),
        Err(DefinitionError::Unsupported) => runner
            .remove_task_exact(task_id)
            .await
            .map_err(|error| error.to_string()),
        Err(DefinitionError::NotFound { .. }) => Ok(false),
        Err(error) => Err(definition_error_message(error)),
    }
}
