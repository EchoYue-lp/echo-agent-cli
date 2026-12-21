//! Cron/定时任务调度模块
//!
//! 提供基于 cron 表达式的定时 Agent 任务调度。
//! Types and store are re-exported from the framework (`echo_agent::scheduler`);
//! `runner` provides the CLI-specific [`runner::build_occurrence_fire_fn`]
//! adapter；`schedule_sqlite` 是调度配置/触发实例业务表的 SQLite 后端。

mod binding;
mod definition_sqlite;
pub mod management;
pub mod notifications;
pub mod runner;
pub(crate) mod runtime_binding;
pub mod schedule_sqlite;
mod service;
#[cfg(all(test, feature = "channels"))]
mod service_tests;
pub(crate) mod tools;
pub use definition_sqlite::SqliteCronDefinitionStore;
pub use service::{CommitQuery, ScheduleCaller, ScheduleService, TaskSnapshot};
pub(crate) use service::{apply_plugin_monitor_create, apply_plugin_monitor_retire};
pub use tools::schema::{
    CreateInput, PauseInput, ScheduleSpec, SelectorInput, TaskSelector, UpdateInput,
};

pub use echo_agent::scheduler::{CronTask, CronTaskStatus, CronTaskStore};
pub use runner::{
    SchedulerRunner, build_occurrence_fire_fn, new_scheduler_runner,
    new_scheduler_runner_with_schedule_store, new_scheduler_runner_with_weixin,
    new_scheduler_runner_with_weixin_and_schedule_store,
};
pub(crate) use runtime_binding::CronRuntimeBinding;
pub use schedule_sqlite::{
    SqliteScheduleStore, ensure_schedule_schema, open_business_schedule_store, open_schedule_store,
};

/// Host metadata key that binds one user schedule to an Echo workspace.
///
/// The framework only persists this opaque metadata. Echo writes it once when
/// the user task is created and reads it from the captured occurrence when the
/// scheduler resolves the original workspace runtime.
pub const TASK_WORKSPACE_METADATA_KEY: &str = "workspace_id";

/// Workspace captured with a cron task, defaulting legacy tasks to global.
pub fn task_workspace_id(task: &CronTask) -> Result<String, String> {
    let Some(value) = task
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(TASK_WORKSPACE_METADATA_KEY))
    else {
        return Ok("global".to_string());
    };
    let workspace = value.as_str().ok_or_else(|| {
        "scheduled task workspace metadata must be a non-empty string".to_string()
    })?;
    if workspace.is_empty() || workspace.trim() != workspace {
        return Err(
            "scheduled task workspace metadata is blank or has surrounding whitespace".to_string(),
        );
    }
    Ok(workspace.to_string())
}

/// Bind a new or edited task to one Echo workspace without discarding other
/// host metadata keys.
pub fn set_task_workspace_metadata(task: &mut CronTask, workspace_id: &str) -> Result<(), String> {
    if workspace_id.is_empty() || workspace_id.trim() != workspace_id {
        return Err("scheduled task workspace must be a non-empty trimmed string".to_string());
    }
    let mut metadata = match task.metadata.take() {
        None => serde_json::Map::new(),
        Some(serde_json::Value::Object(metadata)) => metadata,
        Some(_) => {
            return Err("scheduled task metadata must be a JSON object".to_string());
        }
    };
    metadata.insert(
        TASK_WORKSPACE_METADATA_KEY.to_string(),
        serde_json::Value::String(workspace_id.to_string()),
    );
    task.metadata = Some(serde_json::Value::Object(metadata));
    Ok(())
}

/// Whether a scheduler definition belongs to a plugin monitor rather than a
/// user-created schedule.
///
/// Plugin monitors are scoped as `<scope>:plugin-<id>` and are managed by the
/// plugin lifecycle. Model-facing schedule tools must not list, edit, pause or
/// delete them even though they share the original scheduler runner.
pub fn is_plugin_monitor_task(task: &CronTask) -> bool {
    task.id.split(':').any(|part| part.starts_with("plugin-"))
}

/// Conversation-id prefix owned by the cron scheduler adapter.
///
/// Cron TaskRuns are addressed by this prefix so ordinary boot recovery can
/// tell them apart from chat/background runs: a cron slot is owned by its
/// durable occurrence admission, never by the ordinary recovery launcher.
pub(crate) const CRON_CONVERSATION_PREFIX: &str = "cron:";

/// Stable conversation id for one cron occurrence slot.
///
/// Derived from the durable occurrence id, not from the delivery attempt, so a
/// retried delivery reconstructs exactly the same immutable run identity and
/// `get_or_create_occurrence_run` reads the existing run instead of rejecting
/// the slot as retargeted.
pub(crate) fn cron_conversation_id(scheduler_task_id: &str, occurrence_id: &str) -> String {
    format!("{CRON_CONVERSATION_PREFIX}{scheduler_task_id}:{occurrence_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_metadata_round_trips_and_legacy_defaults_to_global() -> Result<(), String> {
        let mut task = CronTask::new("workspace metadata", "0 9 * * *", "prompt");
        assert_eq!(task_workspace_id(&task)?, "global");
        set_task_workspace_metadata(&mut task, "project-a")?;
        assert_eq!(task_workspace_id(&task)?, "project-a");

        task.metadata = Some(serde_json::json!({"schedule_kind": "cron"}));
        assert_eq!(task_workspace_id(&task)?, "global");
        task.metadata = Some(serde_json::json!({"workspace_id": 7}));
        assert!(task_workspace_id(&task).is_err());
        Ok(())
    }

    #[test]
    fn plugin_monitor_identity_is_recognized_in_global_and_scoped_forms() {
        let mut task = CronTask::new("plugin monitor", "0 9 * * *", "prompt");
        task.id = "plugin-demo-daily".to_string();
        assert!(is_plugin_monitor_task(&task));
        task.id = "workspace-a:plugin-demo-daily".to_string();
        assert!(is_plugin_monitor_task(&task));
        task.id = "plugin-manager-task".to_string();
        assert!(is_plugin_monitor_task(&task));
        task.id = uuid::Uuid::new_v4().to_string();
        assert!(!is_plugin_monitor_task(&task));
    }
}
