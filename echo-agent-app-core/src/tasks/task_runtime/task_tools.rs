//! 普通Run控制工具，沿原调用级宿主scope和真实SQLite owner。
use super::executor::ExecEvent;
use echo_agent::prelude::*;
use echo_agent::tools::{Tool, ToolResult};
use std::sync::Arc;

pub type TraceSink = Arc<dyn Fn(ExecEvent) + Send + Sync>;

// ── Task-local run_id injection (async-safe) ──────────────────────────────

tokio::task_local! {
    /// The run_id of the currently executing task run. Set by the executor via
    /// [`with_run_context`] around the subagent dispatch so tools can read it.
    pub static CURRENT_RUN_ID: String;
    /// The cancel token for the currently executing task run. Set alongside
    /// CURRENT_RUN_ID so the current Run tools can read it.
    pub static CURRENT_CANCEL: tokio_util::sync::CancellationToken;
    /// Delegate nesting depth — incremented each time a subagent is delegated
    /// during tool execution. Used by Task 6 (L3 nesting) to prevent runaway
    /// recursion and to route subagent tool calls correctly.
    pub static CURRENT_DELEGATE_DEPTH: std::cell::Cell<u32>;
    /// An optional trace-sink that forwards [`ExecEvent`] items out of the
    /// executor so the frontend can render real-time execution-flow views. Set
    /// alongside `CURRENT_RUN_ID` by [`with_run_context`].
    pub static CURRENT_TRACE_SINK: Option<TraceSink>;
    /// Exact EKO product-data root plus opaque framework lifetime guards.
    /// The Run tools receive this from their value-carried ToolContext.
    pub static CURRENT_WORKSPACE_IO: Option<crate::state::WorkspaceIoInvocation>;
    /// Existing opaque pool projections carried across tool spawns, not an
    /// execution owner or a second authorization/selection store.
    pub static CURRENT_INVOCATION_RESOURCES: Vec<echo_agent::tools::InvocationResourceGuard>;
}

/// Run `f` with run_id, cancel, delegate_depth, and trace_sink available to all
/// task tools.
///
/// Called by the executor before dispatching task work. Delegate depth starts
/// at 0 and is incremented by the nested delegation layer.
///
/// `cache_user_id` is not threaded here; tools and LLM calls
/// read the single source via `infra::load_or_create_cache_user_id()` instead.
pub async fn with_run_context<F, R>(
    run_id: String,
    cancel: tokio_util::sync::CancellationToken,
    trace_sink: Option<TraceSink>,
    f: F,
) -> R
where
    F: std::future::Future<Output = R>,
{
    let cell_cancel = cancel.clone();
    CURRENT_RUN_ID
        .scope(
            run_id,
            CURRENT_CANCEL.scope(
                cell_cancel,
                CURRENT_DELEGATE_DEPTH.scope(
                    std::cell::Cell::new(0),
                    CURRENT_TRACE_SINK.scope(trace_sink, f),
                ),
            ),
        )
        .await
}

/// Test helper for installing only a run id around one future.
#[cfg(test)]
pub async fn with_run_id<F, R>(run_id: String, f: F) -> R
where
    F: std::future::Future<Output = R>,
{
    let cancel = tokio_util::sync::CancellationToken::new();
    with_run_context(run_id, cancel, None, f).await
}

#[cfg(test)]
pub(crate) fn current_workspace_io() -> Option<crate::state::WorkspaceIoInvocation> {
    CURRENT_WORKSPACE_IO.try_with(Clone::clone).ok().flatten()
}

// ── Helpers ───────────────────────────────────────────────────────────────

pub(crate) fn formal_run_id_for_turn(turn_id: &str) -> String {
    format!("taskrun:{turn_id}")
}

#[cfg(test)]
pub(crate) fn trace_sink_from_tool_context(
    ctx: &echo_agent::tools::ToolContext,
) -> Option<TraceSink> {
    ctx.trace_sink.as_ref().map(|sink| {
        let sink = sink.clone();
        Arc::new(move |event: ExecEvent| {
            if let Ok(value) = serde_json::to_value(event) {
                sink(value);
            }
        }) as TraceSink
    })
}

/// 测试原ToolContext值传递的作用域；生产工具沿ChatToolExecutionScope执行。
#[cfg(test)]
pub(crate) async fn scoped_with_ctx_run_id<F, Fut, R>(
    ctx: &echo_agent::tools::ToolContext,
    workspace_io: Option<crate::state::WorkspaceIoInvocation>,
    f: F,
) -> R
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = R>,
{
    let retained = ctx
        .resource_guards
        .iter()
        .filter(|guard| guard.retains::<crate::agent_pool::AgentPoolPhysicalProjection>())
        .cloned()
        .collect::<Vec<_>>();
    CURRENT_INVOCATION_RESOURCES
        .scope(retained, async move {
            let scoped_run_id = ctx
                .run_id
                .clone()
                .or_else(|| ctx.turn_id.as_deref().map(formal_run_id_for_turn));
            match scoped_run_id {
                Some(rid) => {
                    let cancel = ctx
                        .cancel
                        .as_ref()
                        .map(|c| (**c).clone())
                        .unwrap_or_default();
                    let trace_sink = trace_sink_from_tool_context(ctx);
                    CURRENT_WORKSPACE_IO
                        .scope(
                            workspace_io,
                            CURRENT_CANCEL.scope(
                                cancel,
                                CURRENT_RUN_ID
                                    .scope(rid, CURRENT_TRACE_SINK.scope(trace_sink, f())),
                            ),
                        )
                        .await
                }
                None => CURRENT_WORKSPACE_IO.scope(workspace_io, f()).await,
            }
        })
        .await
}

pub struct CheckRunStatusTool;

impl Tool for CheckRunStatusTool {
    fn name(&self) -> &str {
        "check_run_status"
    }
    fn description(&self) -> &str {
        "Read an admitted Run status and goal. Query success is distinct from the Run outcome."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type":"object",
            "properties":{"run_id":{"type":"string","description":"An existing admitted run_id"}},
            "required":["run_id"]
        })
    }
    fn execute_with_context<'a>(
        &'a self,
        params: ToolParameters,
        ctx: &'a echo_agent::tools::ToolContext,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        let future = Box::pin(async move { Self::do_check(params).await });
        match ctx.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(ctx, future),
            None => Box::pin(async {
                Ok(ToolResult::error(
                    "Run control requires its original invocation",
                ))
            }),
        }
    }
}

impl CheckRunStatusTool {
    async fn do_check(params: ToolParameters) -> echo_agent::error::Result<ToolResult> {
        let run_id = match params.get("run_id").and_then(|v| v.as_str()) {
            Some(id) => id.to_string(),
            None => return Ok(ToolResult::error("run_id is required")),
        };
        let res = match crate::chat_resources::current_chat_resources() {
            Some(r) => r,
            None => {
                return Ok(ToolResult::error(
                    "check_run_status requires an active chat turn",
                ));
            }
        };
        let store = match res.store.clone() {
            Some(s) => s,
            None => return Ok(ToolResult::error("no TaskRuntimeStore available")),
        };
        let Some(conversation) = res.conv_id.clone() else {
            return Ok(ToolResult::error(
                "Run control requires its original conversation",
            ));
        };
        let workspace = res.execution_scope.workspace_id().to_owned();
        let lookup_run_id = run_id.clone();
        match super::executor::TaskRuntimeOperation::new(store)
            .run_store("check TaskRun status tool", move |store| {
                store.get_run_for_conversation(&lookup_run_id, &workspace, &conversation)
            })
            .await
        {
            Ok(Some(run)) => Ok(ToolResult::success(
                serde_json::json!({"run_status":run.status.as_str(),"goal":run.goal,"run_id":run_id})
                    .to_string(),
            )),
            Ok(None) => Ok(ToolResult::error(format!("Run {run_id} not found"))),
            Err(e) => Ok(ToolResult::error(format!("Failed to read run: {e}"))),
        }
    }
}

/// Request cancellation of a background Run; final settlement remains store-owned.
pub struct CancelRunTool;

impl Tool for CancelRunTool {
    fn name(&self) -> &str {
        "cancel_run"
    }
    fn description(&self) -> &str {
        "Request cancellation of a background Run by run_id. cancellation_requested only reports request acceptance; observe the original TaskRuntime status and physical-settlement receipts for completion."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type":"object",
            "properties":{"run_id":{"type":"string"}},
            "required":["run_id"]
        })
    }
    fn execute_with_context<'a>(
        &'a self,
        params: ToolParameters,
        ctx: &'a echo_agent::tools::ToolContext,
    ) -> futures::future::BoxFuture<'a, echo_agent::error::Result<ToolResult>> {
        let future = Box::pin(async move { Self::do_cancel(params).await });
        match ctx.tool_execution_scope.as_ref() {
            Some(scope) => scope.scope(ctx, future),
            None => Box::pin(async {
                Ok(ToolResult::error(
                    "Run control requires its original invocation",
                ))
            }),
        }
    }
}

#[cfg(test)]
#[path = "task_tool_execution_scope_tests.rs"]
mod execution_scope_tests;

impl CancelRunTool {
    async fn do_cancel(params: ToolParameters) -> echo_agent::error::Result<ToolResult> {
        let run_id = match params.get("run_id").and_then(|v| v.as_str()) {
            Some(id) => id.to_string(),
            None => return Ok(ToolResult::error("run_id is required")),
        };
        let res = match crate::chat_resources::current_chat_resources() {
            Some(r) => r,
            None => return Ok(ToolResult::error("cancel_run requires an active chat turn")),
        };
        let store = match res.store.clone() {
            Some(s) => s,
            None => return Ok(ToolResult::error("no TaskRuntimeStore available")),
        };
        let Some(conversation) = res.conv_id.clone() else {
            return Ok(ToolResult::error(
                "Run control requires its original conversation",
            ));
        };
        let workspace = res.execution_scope.workspace_id().to_owned();
        let cancel_run_id = run_id.clone();
        match super::executor::TaskRuntimeOperation::new(store)
            .run_store("cancel TaskRun tool", move |store| {
                store.request_cancel_for_conversation(&cancel_run_id, &workspace, &conversation)
            })
            .await
        {
            Ok(cancellation_requested) => Ok(ToolResult::success(
                serde_json::json!({"run_id": run_id, "cancellation_requested": cancellation_requested}).to_string(),
            )),
            Err(super::store::StoreError::RunNotFound(_)) => Ok(ToolResult::error(format!("Run {run_id} not found"))),
            Err(error) => Ok(ToolResult::error(format!(
                "Failed to cancel run {run_id}: {error}"
            ))),
        }
    }
}
