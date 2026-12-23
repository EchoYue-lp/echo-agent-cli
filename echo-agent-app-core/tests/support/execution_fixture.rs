//! 用生产组装入口取得同一 SQLite 上的 Run、投影和执行回执。
//! 各集成测试二进制内共用进程配额，串行持有真实 shell 的场景。
use std::path::Path;
use std::sync::Arc;

use echo_agent::sandbox::{LocalConfig, LocalSandbox};
use echo_agent::tools::cell::{CommandCellDelta, CommandCellPhase, CommandCellRegistry};
use echo_agent_app_core::api::{
    chat_event_log::ChatEventLog,
    product_data_io::ProductDataIoService,
    tasks::task_runtime::{TaskRuntimeStore, command_cells::CommandCellRuntimeService},
    workspace::{WorkspaceExecutionScope, WorkspaceId},
};
use tokio::time::{Duration, timeout};

pub static SHELL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct ExecutionFixture {
    pub service: Arc<CommandCellRuntimeService>,
    pub store: Arc<TaskRuntimeStore>,
    pub registry: Arc<dyn CommandCellRegistry>,
    io: ProductDataIoService,
}

impl ExecutionFixture {
    pub fn open(root: &Path, workspace: &str) -> anyhow::Result<Self> {
        let db = echo_agent_app_core::api::state::TranscriptStore::open(
            &root.join("tasks/state.sqlite"),
            "command-contract",
            workspace,
        )?;
        let store = Arc::new(TaskRuntimeStore::open_for_workspace_sqlite(
            db.database().clone(),
            workspace,
        )?);
        let log = ChatEventLog::from_database(
            store
                .sqlite_database()
                .ok_or_else(|| anyhow::anyhow!("missing task database"))?,
        )?;
        let io = ProductDataIoService::new();
        let service = CommandCellRuntimeService::new(
            Arc::new(LocalSandbox::new(LocalConfig {
                enable_os_sandbox: false,
                ..Default::default()
            })),
            Arc::new(log),
            io.clone(),
        )
        .map_err(anyhow::Error::msg)?;
        let scope = if workspace == "global" {
            WorkspaceExecutionScope::global(root)
        } else {
            WorkspaceExecutionScope::workspace(&WorkspaceId::from_name(workspace), root)
        };
        let registry = service.scoped(scope, Some(store.clone()));
        Ok(Self {
            service,
            store,
            registry,
            io,
        })
    }

    /// 等真实命令输出或完全排空，出错时保留未预期的进程终态。
    pub async fn wait_for(
        &self,
        cell: &str,
        phase: CommandCellPhase,
    ) -> anyhow::Result<CommandCellDelta> {
        timeout(Duration::from_secs(10), async {
            let mut cursor = 0;
            loop {
                let delta = self.registry.wait(cell, cursor, 100).await?;
                cursor = delta.next_cursor;
                let observed = if phase.is_terminal() {
                    delta.is_drained()
                } else {
                    cursor > 0
                };
                if delta.snapshot.phase == phase && observed {
                    return Ok(delta);
                }
                anyhow::ensure!(
                    !delta.is_drained(),
                    "unexpected terminal cell {:?}",
                    delta.snapshot
                );
            }
        })
        .await?
    }

    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.store
            .begin_operation_shutdown()
            .map_err(anyhow::Error::msg)?;
        self.service.begin_shutdown().map_err(anyhow::Error::msg)?;
        self.store
            .shutdown_operations()
            .await
            .map_err(anyhow::Error::msg)?;
        self.service.shutdown().await.map_err(anyhow::Error::msg)?;
        self.io.begin_shutdown().map_err(anyhow::Error::msg)?;
        self.io.join_shutdown().await.map_err(anyhow::Error::msg)?;
        Ok(())
    }
}
