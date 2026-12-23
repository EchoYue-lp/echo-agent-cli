//! 接纳触发时把任务及通知配置的摘要写入同一 occurrence 的 `host_snapshot`。
//! 发送前按原任务身份核对当前配置。仅保存证明，不复制账号或登录凭据。
//! YAML 配置仍独立持有，改绑与清除需要先暂停并核对未结算记录。

use std::sync::Arc;

use chrono::{DateTime, Utc};
use echo_agent::scheduler::{
    DefinitionError, ScheduleAdmissionHost, ScheduleOccurrenceDraft, SchedulerInvocation,
    definition_generation,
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
    let bytes = echo_agent::utils::canonical_json::canonical_json_bytes(&(
        task,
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
/// `BEGIN IMMEDIATE` transaction. It never writes product tables: format 12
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
mod tests;
