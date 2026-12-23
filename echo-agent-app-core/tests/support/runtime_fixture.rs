//! 原 TaskRuntimeStore 持有写入权，测试仅提供隔离目录和构造入口。
use echo_agent_app_core::api::tasks::task_runtime::{StoreError, TaskRuntimeStore};
use std::sync::Arc;

pub fn fresh() -> Result<TaskRuntimeStore, StoreError> {
    TaskRuntimeStore::new_in_memory().map_err(|error| StoreError::InvalidPlan(error.to_string()))
}

pub struct RuntimeRoot(tempfile::TempDir);

impl RuntimeRoot {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self(tempfile::tempdir()?))
    }

    pub fn open(&self) -> anyhow::Result<Arc<TaskRuntimeStore>> {
        Ok(Arc::new(TaskRuntimeStore::open_for_workspace(
            self.0.path(),
            "test",
        )?))
    }
}
