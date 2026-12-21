//! 11 版 occurrence 不落通知绑定表。本文件保留两条兼容路径：
//!
//! - [`BindingStore`] 是 03d 的进程内 proof 适配，只用于旧构造器/嵌入测试；
//! - [`BindingAdmissionHost`] 是 05b 给 `new_with_sqlite_definitions` 的
//!   `ScheduleAdmissionHost`：在接纳事务内把当时通知配置的 proof 写进
//!   occurrence 的 `host_snapshot`（05a），重启后仍能核对；没有持久
//!   `binding_revision`，所以这是「原版本 proof」而不是同库绑定版本。
//!
//! 绑定仍在 YAML 配置；改绑/清除仍受 03d 的暂停与未决检查约束。

#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use echo_agent::scheduler::{
    DefinitionError, ScheduleAdmissionHost, ScheduleOccurrenceDraft, SchedulerInvocation,
    definition_generation,
};
#[cfg(test)]
use echo_agent::scheduler::{
    ScheduleAdmission, ScheduleClaim, ScheduleConfig, ScheduleOccurrence, ScheduleOccurrenceRecord,
    ScheduleOccurrenceStatus, ScheduleSettlement, ScheduleStore, ScheduleStoreError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{CronRuntimeBinding, CronTask, is_plugin_monitor_task};
use crate::config::ChannelsConfig;
use crate::tasks::task_runtime::weixin_delivery::{WeixinCronDelivery, WeixinDeliveryTarget};

type Proof = [u8; 32];

fn proof(config: &ChannelsConfig, task: &CronTask, at: DateTime<Utc>) -> Result<Proof, String> {
    // 与 WeixinCronBinding::freeze_target 查询的三个配置源一致，包括旧定义键。
    // 只处理原目标引用，不编码账号配置、登录凭据或其他任务的会话。
    let bytes = serde_json::to_vec(&(
        &task.id,
        &task.definition_id,
        &task.created_at,
        task.control_revision,
        super::task_workspace_id(task).map_err(|error| error.to_string())?,
        at,
        config.scheduled_im.get(&task.id),
        config.weixin.notifications.get(&task.id),
        config.weixin.notifications.get(&task.definition_id),
        config.wecom.notifications.get(&task.id),
        config.wecom.notifications.get(&task.definition_id),
    ))
    .map_err(|error| format!("encode notification binding proof: {error}"))?;
    Ok(Sha256::digest(bytes).into())
}

#[cfg(test)]
pub(super) struct BindingStore {
    inner: Arc<dyn ScheduleStore>,
    runtime: Arc<CronRuntimeBinding>,
    admitted: Mutex<HashMap<String, Proof>>,
}

#[cfg(test)]
impl BindingStore {
    pub(super) fn new(inner: Arc<dyn ScheduleStore>, runtime: Arc<CronRuntimeBinding>) -> Self {
        Self {
            inner,
            runtime,
            admitted: Mutex::default(),
        }
    }

    fn admit_with_config(
        &self,
        draft: &ScheduleOccurrenceDraft,
        task: &CronTask,
        config: &ChannelsConfig,
    ) -> Result<ScheduleAdmission, ScheduleStoreError> {
        let fingerprint =
            proof(config, task, draft.scheduled_at).map_err(ScheduleStoreError::Invalid)?;
        let mut admitted = self
            .admitted
            .lock()
            .map_err(|_| ScheduleStoreError::backend("原调度目标不可用"))?;
        let result = self.inner.admit_occurrence(draft)?;
        if let ScheduleAdmission::Enqueued(row) = &result {
            admitted.insert(row.occurrence_id.clone(), fingerprint);
        }
        Ok(result)
    }

    fn matches(
        &self,
        invocation: &SchedulerInvocation,
        config: &ChannelsConfig,
    ) -> Result<(), String> {
        let fingerprint = proof(config, &invocation.task, invocation.scheduled_at)?;
        let admitted = self.admitted.lock().map_err(|_| "原调度目标不可用")?;
        if invocation.recovered_after_owner_loss
            || admitted.get(&invocation.occurrence_id) != Some(&fingerprint)
        {
            return Err("binding_unconfirmed: 无法确认触发时的原通知目标，已阻止本次执行".into());
        }
        Ok(())
    }

    pub(super) async fn freeze(
        &self,
        sender: &dyn WeixinCronDelivery,
        invocation: &SchedulerInvocation,
        workspace: &str,
    ) -> Result<Option<WeixinDeliveryTarget>, String> {
        let state = self.runtime.owner()?;
        // 按原槽精确回读，不能仅凭同名任务或当前定义号复用已接纳的目标。
        let store = self.inner.clone();
        let id = invocation.occurrence_id.clone();
        let row = tokio::task::spawn_blocking(move || store.load_occurrence(&id))
            .await
            .map_err(|_| "binding_unconfirmed: 读取原触发失败")?
            .map_err(|_| "binding_unconfirmed: 原调度库不可用")?
            .ok_or("binding_unconfirmed: 原触发不存在")?;
        let task = &invocation.task;
        if row.schedule_id != task.id
            || row.generation != definition_generation(task)
            || row.scheduled_at != invocation.scheduled_at
            || row.status.is_terminal()
            || super::task_workspace_id(task)? != workspace
            || row.payload.get("task")
                != Some(&serde_json::to_value(task).map_err(|_| "原任务快照无效")?)
        {
            return Err("binding_unconfirmed: 触发与原定义不匹配".into());
        }
        let revision = {
            let config = state.config.app_config.read().await;
            self.matches(invocation, &config.channels)?;
            state.config.configuration_revision()
        };
        // 不持有配置锁调用 M。期间发生发布（包括改回原目标）也不能证明取值时的版本。
        let target = sender.freeze_target(invocation, workspace).await?;
        if revision != state.config.configuration_revision() {
            return Err("binding_unconfirmed: 冻结通知时配置发生变更".into());
        }
        Ok(target)
    }

    fn retire(&self, id: &str) {
        if let Ok(mut admitted) = self.admitted.lock() {
            admitted.remove(id);
        }
    }
}

// 转发保持原 store 的所有身份、错误和事务边界。
#[cfg(test)]
macro_rules! forward {
    ($(fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> $ret:ty;)*) => {
        $(fn $name(&self $(, $arg: $ty)*) -> $ret {
            self.inner.$name($($arg),*)
        })*
    };
}

#[cfg(test)]
impl ScheduleStore for BindingStore {
    fn admit_occurrence(
        &self,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<ScheduleAdmission, ScheduleStoreError> {
        let task: CronTask = serde_json::from_value(
            draft
                .payload
                .get("task")
                .ok_or_else(|| ScheduleStoreError::Invalid("缺少原触发定义".into()))?
                .clone(),
        )
        .map_err(|_| ScheduleStoreError::Invalid("原触发定义无效".into()))?;
        if task.id != draft.schedule_id || definition_generation(&task) != draft.generation {
            return Err(ScheduleStoreError::Invalid("原触发定义与任务不符".into()));
        }
        if is_plugin_monitor_task(&task) {
            return self.inner.admit_occurrence(draft);
        }
        // runner 持有 control_lock。只尝试读取原配置，不能等待发布、联网或重入 runner。
        let state = self.runtime.owner().map_err(ScheduleStoreError::backend)?;
        let config = state
            .config
            .app_config
            .try_read()
            .map_err(|_| ScheduleStoreError::backend("通知配置正在更新"))?;
        self.admit_with_config(draft, &task, &config.channels)
    }

    fn settle_occurrence_claim(
        &self,
        claim: &ScheduleClaim,
        settlement: &ScheduleSettlement,
        at: DateTime<Utc>,
    ) -> Result<bool, ScheduleStoreError> {
        let applied = self.inner.settle_occurrence_claim(claim, settlement, at)?;
        if applied && settlement.status.is_terminal() {
            self.retire(&claim.occurrence.occurrence_id);
        }
        Ok(applied)
    }

    fn settle_occurrence(
        &self,
        id: &str,
        expected: ScheduleOccurrenceStatus,
        status: ScheduleOccurrenceStatus,
        delivery: Option<&str>,
    ) -> Result<bool, ScheduleStoreError> {
        let applied = self
            .inner
            .settle_occurrence(id, expected, status, delivery)?;
        if applied && status.is_terminal() {
            self.retire(id);
        }
        Ok(applied)
    }

    forward! {
        fn load_schedule(&self, id: &str) -> Result<Option<ScheduleConfig>, ScheduleStoreError>;
        fn store_schedule(&self, config: &ScheduleConfig) -> Result<(), ScheduleStoreError>;
        fn update_schedule_control(&self, id: &str, revision: u64, enabled: bool, due: Option<DateTime<Utc>>) -> Result<u64, ScheduleStoreError>;
        fn due_schedules(&self, now: DateTime<Utc>, limit: usize) -> Result<Vec<ScheduleConfig>, ScheduleStoreError>;
        fn load_occurrence(&self, id: &str) -> Result<Option<ScheduleOccurrence>, ScheduleStoreError>;
        fn unsettled_occurrences(&self, limit: usize) -> Result<Vec<ScheduleOccurrence>, ScheduleStoreError>;
        fn claim_occurrence(&self, at: DateTime<Utc>) -> Result<Option<ScheduleClaim>, ScheduleStoreError>;
        fn begin_occurrence_effect(&self, claim: &ScheduleClaim, at: DateTime<Utc>) -> Result<(), ScheduleStoreError>;
        fn in_flight_claims(&self, limit: usize) -> Result<Vec<ScheduleClaim>, ScheduleStoreError>;
        fn in_flight_occurrence(&self, id: &str) -> Result<bool, ScheduleStoreError>;
        fn release_occurrence_claim(&self, claim: &ScheduleClaim, reason: &str, at: DateTime<Utc>) -> Result<bool, ScheduleStoreError>;
        fn store_identity(&self) -> String;
        fn history_snapshot(&self) -> Result<u64, ScheduleStoreError>;
        fn occurrence_history(&self, after: u64, limit: usize) -> Result<Vec<ScheduleOccurrenceRecord>, ScheduleStoreError>;
    }
}

// ── 05b: admission-time proof snapshot (format 11, no binding table) ────────
//
// 05a exposes `ScheduleAdmissionHost::snapshot` inside the occurrence admission
// transaction. With format 11 there is no persistent `binding_revision`; the
// compact substitute is the same configuration proof the 03d in-process map
// used, now stored in the occurrence's `host_snapshot` so a restart and a
// change of the current YAML binding cannot silently retarget an admitted slot.
// This is explicitly NOT a same-transaction binding commit (see handoff).

const HOST_SNAPSHOT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostBindingSnapshot {
    v: u32,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proof: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    definition_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    control_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
}

/// `ScheduleAdmissionHost` for the sqlite-definition runner (05a).
///
/// The callback is synchronous and runs inside `SqliteScheduleStore::admit`'s
/// `BEGIN IMMEDIATE` transaction. It never writes product tables: format 11
/// has no binding table, so it only records the admission-time proof.
pub(super) struct BindingAdmissionHost {
    runtime: Arc<CronRuntimeBinding>,
}

impl BindingAdmissionHost {
    pub(super) fn new(runtime: Arc<CronRuntimeBinding>) -> Self {
        Self { runtime }
    }
}

impl ScheduleAdmissionHost for BindingAdmissionHost {
    fn snapshot(
        &self,
        _tx: &echo_agent::sqlite::rusqlite::Transaction<'_>,
        _scope: &str,
        draft: &ScheduleOccurrenceDraft,
    ) -> Result<Option<serde_json::Value>, DefinitionError> {
        snapshot_admission(&self.runtime, draft).map(Some)
    }
}

fn snapshot_admission(
    runtime: &CronRuntimeBinding,
    draft: &ScheduleOccurrenceDraft,
) -> Result<serde_json::Value, DefinitionError> {
    let raw_task = draft
        .payload
        .get("task")
        .cloned()
        .ok_or_else(|| DefinitionError::Invalid("occurrence payload has no task".into()))?;
    let task: CronTask = serde_json::from_value(raw_task)
        .map_err(|error| DefinitionError::Invalid(format!("occurrence task: {error}")))?;
    if task.id != draft.schedule_id || definition_generation(&task) != draft.generation {
        return Err(DefinitionError::Invalid(
            "occurrence task identity does not match its draft".into(),
        ));
    }
    if is_plugin_monitor_task(&task) {
        return Ok(serde_json::json!({
            "v": HOST_SNAPSHOT_VERSION,
            "kind": "none",
        }));
    }
    let state = runtime
        .owner()
        .map_err(|error| DefinitionError::HostRejected(format!("binding_unconfirmed: {error}")))?;
    let config = state.config.app_config.try_read().map_err(|_| {
        DefinitionError::HostRejected("binding_unconfirmed: 通知配置正在更新".into())
    })?;
    let fingerprint = proof(&config.channels, &task, draft.scheduled_at)
        .map_err(DefinitionError::HostRejected)?;
    let workspace_id = super::task_workspace_id(&task).map_err(DefinitionError::HostRejected)?;
    Ok(serde_json::json!({
        "v": HOST_SNAPSHOT_VERSION,
        "kind": "bound",
        "proof": hex::encode(fingerprint),
        "task_id": task.id,
        "definition_generation": definition_generation(&task),
        "control_revision": task.control_revision,
        "workspace_id": workspace_id,
    }))
}

/// Verify the durable admission proof and freeze the original target.
///
/// Recomputes the proof against the *current* YAML snapshot. A rerun of the
/// same slot after the binding changed fails closed before any Run is created;
/// an existing Run keeps its original frozen snapshot untouched.
pub(super) async fn freeze_from_host_snapshot(
    runtime: &Arc<CronRuntimeBinding>,
    sender: &dyn WeixinCronDelivery,
    invocation: &SchedulerInvocation,
    workspace: &str,
) -> Result<Option<WeixinDeliveryTarget>, String> {
    let raw = invocation
        .host_snapshot()
        .ok_or("binding_unconfirmed: 原触发缺少版本快照")?;
    let snapshot: HostBindingSnapshot = serde_json::from_value(raw.clone())
        .map_err(|_| "binding_unconfirmed: 原触发版本快照无效")?;
    if snapshot.v != HOST_SNAPSHOT_VERSION {
        return Err("binding_unconfirmed: 原触发版本快照版本未知".into());
    }
    let generation = definition_generation(&invocation.task);
    if snapshot.task_id.as_deref() != Some(invocation.task.id.as_str())
        || snapshot.definition_generation.as_deref() != Some(generation.as_str())
        || snapshot.control_revision != Some(invocation.task.control_revision)
        || snapshot.workspace_id.as_deref() != Some(workspace)
    {
        return Err("binding_unconfirmed: 触发与原版本不匹配".into());
    }
    if snapshot.kind == "none" {
        return Ok(None);
    }
    if snapshot.kind != "bound" {
        return Err("binding_unconfirmed: 未知的版本快照类型".into());
    }
    let expected = snapshot
        .proof
        .ok_or("binding_unconfirmed: 原触发缺少目标 proof")?;
    let state = runtime.owner()?;
    let revision = state.config.configuration_revision();
    let actual = {
        let config = state.config.app_config.read().await;
        hex::encode(proof(
            &config.channels,
            &invocation.task,
            invocation.scheduled_at,
        )?)
    };
    if actual != expected {
        return Err("binding_unconfirmed: 触发时原通知目标已变更，已阻止本次执行".into());
    }
    let target = sender.freeze_target(invocation, workspace).await?;
    if state.config.configuration_revision() != revision {
        return Err("binding_unconfirmed: 冻结通知时配置发生变更".into());
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft_for(task: CronTask, at: DateTime<Utc>) -> ScheduleOccurrenceDraft {
        let generation = definition_generation(&task);
        let control_revision = task.control_revision;
        let schedule_id = task.id.clone();
        ScheduleOccurrenceDraft {
            schedule_id,
            generation,
            scheduled_at: at,
            occurrence_id: None,
            payload: serde_json::json!({
                "task": task,
                "control_revision": control_revision,
                "scheduled_at": at,
                "trigger": "scheduled",
            }),
        }
    }

    #[test]
    fn host_snapshot_for_plugin_is_an_explicit_none() {
        let runtime = CronRuntimeBinding::new(echo_agent::agent::CancellationToken::new());
        let mut monitor = CronTask::new("plugin: daily", "0 9 * * *", "plugin work");
        monitor.id = "global:plugin-demo-daily".to_string();
        let draft = draft_for(monitor, Utc::now());
        let snapshot = snapshot_admission(&runtime, &draft).expect("plugin snapshot");
        assert_eq!(
            snapshot["v"].as_u64(),
            Some(u64::from(HOST_SNAPSHOT_VERSION))
        );
        assert_eq!(snapshot["kind"], "none");
    }

    #[test]
    fn host_snapshot_without_owner_fails_closed() {
        let runtime = CronRuntimeBinding::new(echo_agent::agent::CancellationToken::new());
        let task = CronTask::new("daily report", "0 9 * * *", "work");
        let draft = draft_for(task, Utc::now());
        let error =
            snapshot_admission(&runtime, &draft).expect_err("unbound owner must fail closed");
        assert!(matches!(error, DefinitionError::HostRejected(_)));
    }

    #[test]
    fn host_snapshot_rejects_a_draft_whose_task_identity_differs() {
        let runtime = CronRuntimeBinding::new(echo_agent::agent::CancellationToken::new());
        let task = CronTask::new("daily report", "0 9 * * *", "work");
        let mut draft = draft_for(task, Utc::now());
        draft.generation = "another-generation".to_string();
        let error = snapshot_admission(&runtime, &draft).expect_err("identity mismatch");
        assert!(matches!(error, DefinitionError::Invalid(_)));
    }

    #[test]
    fn host_snapshot_round_trips_and_rejects_unknown_fields() {
        let snapshot = HostBindingSnapshot {
            v: HOST_SNAPSHOT_VERSION,
            kind: "bound".to_string(),
            proof: Some("proof".to_string()),
            task_id: Some("task".to_string()),
            definition_generation: Some("gen".to_string()),
            control_revision: Some(7),
            workspace_id: Some("global".to_string()),
        };
        let value = serde_json::to_value(&snapshot).expect("serialize snapshot");
        let restored: HostBindingSnapshot =
            serde_json::from_value(value.clone()).expect("deserialize snapshot");
        assert_eq!(restored.proof.as_deref(), Some("proof"));
        let mut forged = value;
        forged["forged"] = serde_json::json!(true);
        assert!(serde_json::from_value::<HostBindingSnapshot>(forged).is_err());
    }
}
