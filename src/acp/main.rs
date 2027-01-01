//! 独立的 Echo ACP 入口。仅使用显式配置和单独的会话目录。
mod config;
mod directories;
mod factory;
mod transport;

use agent_client_protocol::ConnectTo;
use anyhow::{Context, Result};
use clap::Parser;
use echo_agent::acp::{AcpAdapterConfig, AcpAgentAdapter, AcpManagedHost};
use std::{path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(version, about = "以标准 ACP v1 在 stdin/stdout 上运行 Echo")]
struct Args {
    /// JSON 配置文件，工作区和历史存储均须显式指定。
    #[arg(long)]
    config: PathBuf,
    /// 校验配置与凭据引用，不启动会话、模型请求或 MCP 进程。
    #[arg(long)]
    check_config: bool,
}

async fn run(args: Args) -> Result<()> {
    let config = config::Config::read(&args.config)?;
    let options = config.options()?;
    if args.check_config {
        config.validate_credentials()?;
        let _ = AcpManagedHost::new(options, config)?;
        return Ok(());
    }
    let host = AcpManagedHost::new(options, config)?;
    let adapter = AcpAgentAdapter::managed(
        host,
        AcpAdapterConfig {
            name: "echo-agent-acp".into(),
            title: "Echo".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            max_sessions: 16,
            max_prompt_chars: 4 * 1024 * 1024,
            ..Default::default()
        },
    )?;
    let owner = adapter.close_owner();
    let connection = Box::pin(adapter.connect_to(transport::stdio())).await;
    let cleanup = owner.close().await;
    if let Err(error) = cleanup {
        anyhow::bail!(
            "ACP cleanup incomplete: {} (transport failed: {})",
            error.message,
            connection.is_err()
        );
    }
    connection.context("ACP connection failed")
}

fn main() -> ExitCode {
    let args = Args::parse();
    // 与桌面回放的栈预算一致，覆盖未优化构建中的完整流式工具路径。
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .context("starting ACP runtime")
        .and_then(|runtime| runtime.block_on(run(args)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("echo-agent-acp: {error}");
            ExitCode::FAILURE
        }
    }
}
