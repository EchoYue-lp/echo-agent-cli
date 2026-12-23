//! 真实的应用空库和调度定义事务。调用方仅提供原测试需要的触发回调。
use super::{CronTask, SchedulerRunner, open_business_schedule_store};
use echo_agent::{agent::CancellationToken, scheduler::OccurrenceFireFn};
use std::path::Path;

pub(crate) async fn sqlite_runner(
    root: &Path,
    cancel: CancellationToken,
    fire: OccurrenceFireFn,
) -> anyhow::Result<SchedulerRunner> {
    let db = crate::state::sqlite::open_global_database_in(root)?;
    let store = open_business_schedule_store(&db)?;
    Ok(SchedulerRunner::new_with_sqlite_definitions(store, cancel, fire, None).await?)
}

pub(crate) async fn install_test_definition(
    runner: &SchedulerRunner,
    task: CronTask,
) -> anyhow::Result<CronTask> {
    use echo_agent::scheduler::{DefinitionChange, HostChange};
    let receipt = runner
        .compare_and_apply(
            DefinitionChange::Create(task),
            echo_agent::agent::CancellationToken::new(),
            |_, _, _, _| Ok((HostChange::Unchanged, ())),
        )
        .await?;
    receipt
        .current
        .ok_or_else(|| anyhow::anyhow!("created schedule lost its current definition"))
}
