//! 06d：应用代际退出的两阶段顺序与驱动（从 `runtime.rs` 原样迁出，行为不变）。
//!
//! 阶段一（[`begin_application_shutdown`]，不 await）：关闭所有应用级接纳并
//! 广播取消；每个 producer 先看到接纳关闭或共享取消，再等依赖 owner。
//! 阶段二（[`join_application_lifecycle`]）：按原顺序 await 已接纳 owner，
//! 单个失败继续并聚合进 receipt；任一 owner 未结算时保留原 owner/continuation，
//! 返回非 final observation，绝不把未完成写成成功。
//!
//! 顺序表 `APPLICATION_SHUTDOWN_ORDER` 只作文档/测试核对（`#[allow(dead_code)]`），
//! 不进入产品判定。`ApplicationLifecycleOwner::{begin_shutdown, join_owned}` 在
//! `runtime.rs` 一行委派到本模块；公共类型/字段/回执形状不变。

use crate::runtime::{
    ApplicationLifecycleOwner, ApplicationLifecycleReason, ApplicationLifecycleReceipt,
    record_analysis_cleanup_outcomes,
};
use echo_agent::agent::Agent;
use futures::FutureExt;

/// 阶段二唯一顺序（文档锚点；`join_application_lifecycle` 逐段按此顺序）。
#[allow(dead_code)]
pub(crate) const APPLICATION_SHUTDOWN_ORDER: &[&str] = &[
    "agent deliveries",
    "foreground turns",
    "analysis cleanup",
    "model mutations",
    "background tasks",
    "external owners",
    "background reviews",
    "workspace transition",
    "scheduler",
    "IM channels",
    "TaskRun drivers",
    "TaskRuntime operations",
    "command cells",
    "retained cleanup debt",
    "interactive terminal",
    "product-data I/O",
    "config watcher",
    "workspace execution owners",
    "AgentPool known executions",
    "primary Agent close",
    "workspace runtimes",
    "AgentPool shutdown",
    "terminal close_all",
    "plugin runtime",
    "MCP config runtime",
    "subagent projection",
];

/// Synchronously close every application-level admission path and broadcast
/// cancellation. No task is awaited in this phase.
pub(crate) fn begin_application_shutdown(
    owner: &mut ApplicationLifecycleOwner,
    reason: ApplicationLifecycleReason,
    primary_error: Option<anyhow::Error>,
) -> ApplicationLifecycleReceipt {
    let mut receipt = ApplicationLifecycleReceipt::new(reason, primary_error);
    if owner.shutdown_begun {
        receipt.record(
            "application lifecycle",
            "shutdown admission was already closed",
        );
        return receipt;
    }
    owner.shutdown_begun = true;

    // Phase one: no joins. Every producer sees admission close or a shared
    // cancellation broadcast before teardown waits on a dependent owner.
    owner.root_cancel.cancel();
    if let Some(state) = owner.app_state.as_ref() {
        state.terminal.begin_shutdown();
    }
    if let Some(product_data_io) = owner.product_data_io.as_ref()
        && let Err(error) = product_data_io.begin_shutdown()
    {
        receipt.record("product-data I/O", error);
    }
    if let Some(state) = owner.app_state.as_ref()
        && let Err(error) = state.broadcast_application_shutdown()
    {
        receipt.record("application admission", error);
    } else if owner.app_state.is_none() {
        if let Some(store) = owner.task_runtime_store.as_ref()
            && let Err(error) = store.begin_run_driver_shutdown()
        {
            receipt.record("TaskRun driver admission", error);
        }
        if let Some(store) = owner.task_runtime_store.as_ref()
            && let Err(error) = store.begin_operation_shutdown()
        {
            receipt.record("TaskRuntime operation admission", error);
        }
        if let Some(pool) = owner.pool.as_ref() {
            pool.begin_shutdown();
        }
        if let Some(integration) = owner.review_integration.as_ref() {
            integration.begin_background_review_shutdown();
        }
        if let Some(runtime) = owner.command_cell_runtime.as_ref()
            && let Err(error) = runtime.begin_shutdown()
        {
            receipt.record("command cells", error);
        }
    }
    for external in &mut owner.external_owners {
        if let Some(begin) = external.begin.take()
            && let Err(error) = begin()
        {
            receipt.record(external.name.clone(), error);
        }
    }
    // Metadata only: never cache a root-bearing public observation here.
    let mut begun = receipt.clone();
    begun.continuation = None;
    owner.begin_receipt = Some(begun);
    receipt
}

/// 阶段二：await 已接纳的所有 owner，失败不跳过后续，原子聚合进同一 receipt。
/// 返回 `(uncertain, receipt)`；`uncertain` 为真时原 owner 必须继续保留。
pub(crate) async fn join_application_lifecycle(
    owner: &mut ApplicationLifecycleOwner,
    mut receipt: ApplicationLifecycleReceipt,
) -> (bool, ApplicationLifecycleReceipt) {
    if owner.cleanup_panicked {
        receipt.record_retained(
            "application lifecycle",
            "original cleanup panicked; no physical completion evidence",
        );
        return (true, receipt);
    }
    if !owner.shutdown_begun {
        receipt.record(
            "application lifecycle",
            "join requested before shutdown admission closed",
        );
        let begin_receipt = owner.begin_shutdown(receipt.reason, None);
        receipt.failures.extend(begin_receipt.failures);
    }

    if !owner.normal_drained {
        // Phase two: settle accepted work. Continue after every failure so one
        // broken owner cannot suppress cleanup of later process resources.
        if let Some(state) = owner.app_state.as_ref() {
            if let Err(error) = state.shutdown_agent_deliveries().await {
                receipt.record("Agent deliveries", error);
            }
            if let Err(error) = state.session.foreground_turns.shutdown().await {
                receipt.record("foreground turns", error);
            }
            record_analysis_cleanup_outcomes(
                &mut receipt,
                state.join_analysis_run_shutdown().await,
            );
            if let Err(error) = state.shutdown_model_mutations().await {
                receipt.record("model mutations", error);
            }
        }

        for task in std::mem::take(&mut owner.background_tasks) {
            if let Err(error) = task.handle.await {
                receipt.record(task.name, error);
            }
        }
        for external in &mut owner.external_owners {
            // Do not additionally drop the poisoned future or the original
            // outer Owner/bundles. Foreign unwind may already have destroyed
            // its own internal locals; that is not recoverable proof.
            // Never repoll this future.
            match std::panic::AssertUnwindSafe(external.join.as_mut())
                .catch_unwind()
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => receipt.record(external.name.clone(), error),
                Err(_) => {
                    external.join_panicked = true;
                    receipt.record_retained(external.name.clone(), "original external owner join panicked; resources retained without a physical receipt");
                }
            }
        }
        owner.external_owners.retain(|owner| owner.join_panicked);
        if let Some(integration) = owner.review_integration.as_ref()
            && let Err(error) = integration.shutdown_background_reviews().await
        {
            receipt.record("background reviews", error);
        }
        if let Some(state) = owner.app_state.as_ref()
            && let Err(error) = state.join_workspace_transition().await
        {
            receipt.record("workspace transition", error);
        }
    }
    // Re-observe the original slot on every real continuation poll. A
    // previous observation does not settle this dependency of Agent close.
    let scheduler_uncertain = if let Some(state) = owner.app_state.as_ref() {
        match state.shutdown_scheduler().await {
            Ok(()) => false,
            Err(error) => {
                receipt.record_retained("scheduler", error);
                true
            }
        }
    } else {
        false
    };
    #[cfg(feature = "channels")]
    let channels_uncertain = if let Some(channels) = owner.channel_runtime.as_ref() {
        match channels.observe_shutdown().await {
            Ok(Some(failures)) => {
                for error in failures {
                    receipt.record_retained("IM channel completed failure", error);
                }
                false
            }
            // 原producer还在关闭；continuation保有原资源，这个观察不是失败事实。
            Ok(None) => true,
            Err(error) => {
                receipt.record_retained("IM channel original owners", error);
                true
            }
        }
    } else {
        false
    };
    #[cfg(not(feature = "channels"))]
    let channels_uncertain = false;
    if !owner.normal_drained {
        if let Some(store) = owner.task_runtime_store.as_ref() {
            if let Err(error) = store.shutdown_run_drivers().await {
                receipt.record("TaskRun drivers", error);
            }
            if let Err(error) = store.shutdown_operations().await {
                receipt.record("TaskRuntime operations", error);
            }
        }
        // Bootstrap rollback has no AppState yet. The command service owns a
        // ProductData flow, so both paths must settle it before the aggregate join.
        if let Some(state) = owner.app_state.as_ref() {
            if let Err(error) = state.shutdown_command_cells().await {
                receipt.record("command cells", error);
            }
        } else if let Some(runtime) = owner.command_cell_runtime.as_ref()
            && let Err(error) = runtime.shutdown().await
        {
            receipt.record("command cells", error);
        }
        owner.normal_drained = true;
    }
    // A resumed owner retries only original known cleanup debt, never Agent work.
    if let Some(store) = owner.task_runtime_store.as_ref()
        && let Err(error) = store.retry_run_settlement_debts().await
    {
        receipt.record_retained("TaskRun cleanup debt", error);
    }
    if let Some(state) = owner.app_state.as_ref() {
        for error in state.session.analysis_runs.retry_retained_cleanup() {
            receipt.record_retained("analysis original cleanup debt", error);
        }
    }
    // Human PTYs may retain a Workspace I/O receipt. Close and observe
    // only those sessions before joining host/data owners; the shared SSH
    // authentication masters remain dependencies of Agent/file execution
    // and are closed by the original close_all stage after it settles.
    let mut interactive_terminal_uncertain = false;
    if let Some(state) = owner.app_state.as_ref()
        && let Err(error) = state.terminal.close_interactive_sessions().await
    {
        interactive_terminal_uncertain = true;
        receipt.record_retained("interactive terminal original child/reader", error);
    }
    // Product-data admission was sealed in phase one. Extension mutations
    // hold an owned flow while their durable commit and specialist fanout
    // settle, so this join must complete while the pool and specialist
    // runtimes they captured are still alive.
    if let Some(product_data_io) = owner.product_data_io.as_ref()
        && let Err(error) = product_data_io.join_shutdown().await
    {
        receipt.record_retained("product-data I/O", error);
    }
    // Stop the producer that can mutate Agent configuration before asking
    // the same Agent's close authority to drain. Tool/plugin/MCP
    // dependencies themselves stay alive until that close actually succeeds.
    if let Some(watcher) = owner.config_watcher.take()
        && let Err(error) = watcher.shutdown().await
    {
        receipt.record_retained("config watcher", error);
    }
    let mut uncertain = interactive_terminal_uncertain
        || scheduler_uncertain
        || channels_uncertain
        || owner
            .external_owners
            .iter()
            .any(|owner| owner.join_panicked);
    if let Some(state) = owner.app_state.as_ref() {
        if let Err(error) = state.workspace.runtimes.join_known_shutdown().await {
            receipt.record_retained("workspace execution owners", error);
        }
        uncertain |= state.session.foreground_turns.has_retained_observation();
        uncertain |= state.session.analysis_runs.has_retained_owners();
        uncertain |= state.workspace.runtimes.has_unsettled_owners().await;
    }
    if let Some(store) = owner.task_runtime_store.as_ref() {
        uncertain |= store.has_unsettled_driver_resources();
    }
    if let Some(pool) = owner.pool.as_ref() {
        if let Err(error) = pool.join_known_executions().await {
            receipt.record_retained("AgentPool original owners", error);
        }
        uncertain |= pool.has_unsettled_executions();
    }
    if let Some(io) = owner.product_data_io.as_ref() {
        uncertain |= io.has_unsettled_flows();
    }
    // A shared Agent/ToolManager is a dependency of an uncertain original
    // execution. Do not close it merely to manufacture a drained receipt.
    // Independent C flows/leases/hosts above still received their real joins.
    if !uncertain && !owner.primary_closed {
        if let Some(agent) = owner.primary_agent.as_ref() {
            match agent
                .read_async(|agent| Box::pin(async move { agent.close().await }))
                .await
            {
                Ok(()) => owner.primary_closed = true,
                Err(error) => {
                    uncertain = true;
                    receipt.record_retained("primary Agent original close", error);
                }
            }
        } else {
            owner.primary_closed = true;
        }
    }
    if uncertain {
        // 保留原Owner/continuation即表达未完成；不能把‘仍在途’写成永久failure。
        // 上方已保留真实错误，后续原物理final不会清删那些历史失败。
        // Keep the original Owner, AppState and dependency resources; the
        // publication is observation only, never a final drained receipt.
        return (true, receipt);
    }
    #[cfg(test)]
    if let Some(started) = owner.specialist_teardown_started.take() {
        let _ = started.send(());
    }
    if let Some(state) = owner.app_state.as_ref()
        && let Err(error) = state.shutdown_workspace_runtimes().await
    {
        receipt.record("workspace runtimes", error);
    }
    if let Some(pool) = owner.pool.as_ref()
        && let Err(error) = pool.shutdown().await
    {
        receipt.record("agent pool", error);
    }
    if let Some(state) = owner.app_state.as_ref()
        && let Err(error) = state.terminal.close_all().await
    {
        receipt.record_retained("terminal sessions original child/reader", error);
        return (true, receipt);
    }

    if let Some(runtime) = owner.plugin_runtime.as_ref()
        && let Err(error) = runtime.shutdown().await
    {
        receipt.record("plugin runtime", error);
    }
    if let Some(runtime) = owner.mcp_config_runtime.as_ref() {
        runtime.shutdown().await;
    }
    if let Some(service) = owner.subagent_projection.as_ref()
        && let Err(error) = service.shutdown_and_join().await
    {
        receipt.record("Subagent event projection", error);
    }
    (false, receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn shutdown_order_is_two_phase_and_never_skips_a_later_owner() {
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());

        let begin_order = Arc::clone(&order);
        let join_order = Arc::clone(&order);
        owner.track_external_owner(
            "first",
            move || {
                begin_order.lock().unwrap().push("begin:first");
                Ok(())
            },
            async move {
                join_order.lock().unwrap().push("join:first");
                Ok(())
            },
        );

        let begin_order = Arc::clone(&order);
        let join_order = Arc::clone(&order);
        owner.track_external_owner(
            "failing",
            move || {
                begin_order.lock().unwrap().push("begin:failing");
                Err("injected begin failure".to_string())
            },
            async move {
                join_order.lock().unwrap().push("join:failing");
                Err("injected join failure".to_string())
            },
        );

        let begin_order = Arc::clone(&order);
        let join_order = Arc::clone(&order);
        owner.track_external_owner(
            "last",
            move || {
                begin_order.lock().unwrap().push("begin:last");
                Ok(())
            },
            async move {
                join_order.lock().unwrap().push("join:last");
                Ok(())
            },
        );

        let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
        let begins: [&str; 3] = ["begin:first", "begin:failing", "begin:last"];
        assert_eq!(
            order.lock().unwrap().as_slice(),
            begins.as_slice(),
            "phase one must begin every external owner without awaiting any join"
        );
        assert_eq!(receipt.failures.len(), 1);
        assert_eq!(receipt.failures[0].owner, "failing");

        let receipt = owner.join(receipt).await;
        let phased: [&str; 6] = [
            "begin:first",
            "begin:failing",
            "begin:last",
            "join:first",
            "join:failing",
            "join:last",
        ];
        assert_eq!(
            order.lock().unwrap().as_slice(),
            phased.as_slice(),
            "a failed owner must not skip later joins"
        );
        assert_eq!(receipt.failures.len(), 2);
        assert!(receipt.continuation.is_none());
    }
}
