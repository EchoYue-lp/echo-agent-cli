//! Cron/定时任务调度模块
//!
//! 提供基于 cron 表达式的定时 Agent 任务调度。
//! Types and store are re-exported from the framework (`echo_agent::scheduler`);
//! `runner` provides the CLI-specific [`runner::build_occurrence_fire_fn`]
//! adapter；`schedule_sqlite` 是调度配置/触发实例业务表的 SQLite 后端。

mod definition_sqlite;
pub mod management;
pub mod runner;
pub mod schedule_sqlite;
pub use definition_sqlite::SqliteCronDefinitionStore;

pub use echo_agent::scheduler::{CronTask, CronTaskStatus, CronTaskStore};
pub use runner::{
    SchedulerRunner, build_occurrence_fire_fn, new_scheduler_runner,
    new_scheduler_runner_with_schedule_store, new_scheduler_runner_with_weixin,
    new_scheduler_runner_with_weixin_and_schedule_store,
};
pub use schedule_sqlite::{
    SqliteScheduleStore, ensure_schedule_schema, open_business_schedule_store, open_schedule_store,
};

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
