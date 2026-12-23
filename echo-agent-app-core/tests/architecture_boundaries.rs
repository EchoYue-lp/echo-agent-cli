//! 运行合同检查真实生产入口。这里额外禁止已迁出的业务逻辑重返组合根、执行层或第二份日志。
const APP: &str = include_str!("../src/state/app_state.rs");
const TASK: &str = include_str!("../src/tasks/task_runtime/store/runtime.rs");
const TOOL: &str = include_str!("../src/tool_execution.rs");
const CELLS: &str = include_str!("../src/tasks/task_runtime/command_cells.rs");
const LOG: &str = include_str!("../src/chat_event_log/chat_event_store.rs");
const PROJECTION: &str = include_str!("../src/chat_event_log/projection.rs");
const EXECUTION: &str = include_str!("../../../echo-agent/echo-state/src/sqlite/execution.rs");
const TOOL_STORE: &str =
    include_str!("../../../echo-agent/echo-state/src/sqlite/tool_execution.rs");
const REPLAY: &str = include_str!("../../../echo-agent/echo-core/src/execution/replay.rs");
const KERNEL: &str = include_str!("../../../echo-agent/echo-core/src/execution.rs");

#[test]
fn composition_does_not_execute_product_commands_or_sql() {
    for signature in [
        "fn apply_model_mutation_inner(",
        "fn update_channels_config_owned",
        "fn create_conversation_owned(",
        "fn delete_conversation_scoped(",
        "fn reconcile_task_runs_at_boot(",
        "fn send_agent_message_owned(",
        "fn set_tool_enabled(",
        "fn switch_workspace_inner_locked(",
        "fn shutdown_command_cells(",
        "fn compress_conversation_owned(",
        "impl crate::agent_control::AgentControlAppOps",
        ".transaction_blocking(",
        ".execute_batch(",
        "SELECT ",
        "UPDATE echo_",
        ".read_output(",
        ".wait_terminal(",
    ] {
        assert!(
            !APP.contains(signature),
            "application root regained {signature}"
        );
    }
    for entry in [
        "AppStateComposition::compose",
        "WorkspaceAccess::new",
        "ModelConfigService::new",
        "ConversationService::new",
        "TaskRuntimeService::new",
        "AgentDeliveryService::new",
        "WorkspaceService::new",
        "ToolSettings::new",
        "ExtensionAccess::new",
        "broadcast_application_shutdown",
    ] {
        assert!(APP.contains(entry), "missing composition entry {entry}");
    }
    for (owner, body) in [
        (
            include_str!("../src/state/agent_control_ops.rs"),
            "impl crate::agent_control::AgentControlAppOps",
        ),
        (
            include_str!("../src/state/agent_delivery.rs"),
            "agent_router.enqueue(message)",
        ),
        (
            include_str!("../src/state/task_runtime_service.rs"),
            "TaskRunBootReconciler::for_store",
        ),
        (
            include_str!("../src/state/model_config_service.rs"),
            "fn apply_model_mutation_inner(",
        ),
        (
            include_str!("../src/state/tool_settings.rs"),
            "fn set_tool_enabled(",
        ),
        (
            include_str!("../src/state/conversation_service.rs"),
            "fn delete_conversation_tree_with_runtime(",
        ),
        (
            include_str!("../src/state/workspace_transition.rs"),
            "fn switch_workspace_inner_locked(",
        ),
    ] {
        assert!(owner.contains(body), "missing domain operation {body}");
    }
}

#[test]
fn framework_is_independent_and_only_it_writes_executions() {
    for core in [EXECUTION, TOOL_STORE, KERNEL, REPLAY] {
        for product in [
            "echo_product_",
            "TaskRuntimeStore",
            "ChatEventLog",
            "AppState",
            "echo_agent_app_core",
            "TaskRunStatus",
        ] {
            assert!(
                !core.contains(product),
                "kernel gained product dependency {product}"
            );
        }
    }
    for app in [
        LOG,
        PROJECTION,
        CELLS,
        TOOL,
        TASK,
        include_str!("../src/tasks/task_runtime/business_tables/store.rs"),
        include_str!("../src/tasks/task_runtime/agent_invocation_store.rs")
            .split(
                "#[cfg(test)]
mod ",
            )
            .next()
            .unwrap_or_default(),
    ] {
        for mutation in [
            "INSERT INTO echo_exec_",
            "UPDATE echo_exec_",
            "DELETE FROM echo_exec_",
            "CREATE TABLE IF NOT EXISTS echo_exec_",
        ] {
            assert!(
                !app.contains(mutation),
                "host bypassed execution writer via {mutation}"
            );
        }
    }
    assert!(EXECUTION.contains("fn reconcile_after_restart"));
    assert!(TOOL_STORE.contains("execution::settle_current_in"));
    assert!(CELLS.contains("CommandCellWatcher::drain_retained"));
    assert!(CELLS.contains(".prepare_persisted("));
    assert!(CELLS.contains(".cancel_in_scope("));
    assert!(TOOL.contains("calls::finish_in("));
    assert!(TOOL.contains("calls::read_page("));
    assert!(TASK.contains("ExecutionStore::reconcile_after_restart"));
    for duplicate in [
        "tokio::process::Command",
        "std::process::Command",
        "kill_process_group(",
        "fn read_pipe(",
    ] {
        assert!(
            !CELLS.contains(duplicate),
            "command adapter owns {duplicate}"
        );
    }
}

#[test]
fn one_sql_log_supplies_the_frozen_window_and_current_position() {
    for mechanism in [
        "StreamAddress::new",
        "append_through(",
        ".select(tail, cursor,",
        "window",
        "read_change_snapshot_in(",
    ] {
        assert!(
            LOG.contains(mechanism),
            "missing replay contract {mechanism}"
        );
    }
    assert!(PROJECTION.contains("replay_kernel::advance("));
    assert!(!REPLAY.contains("rusqlite"));
    assert!(!REPLAY.contains("std::fs"));
    let schema = include_str!("../src/state/business_schema.rs");
    assert!(schema.contains("EXECUTION_DDL"));
    assert!(schema.contains("CHAT_EVENT_DDL"));
    assert!(!schema.contains("ensure_journal_schema"));
    assert!(TASK.contains("self.current_run_headers("));
    assert!(!TASK.contains(".file_store()?"));
    assert!(!TASK.contains("self.shadow.list_task_query_run_ids("));
}

#[test]
fn retired_host_paths_are_not_reintroduced() {
    let composition = include_str!("../src/state/mod.rs");
    let manual = include_str!("../src/manual_compression.rs");
    let task_modules = include_str!("../src/tasks/task_runtime/mod.rs");
    let query = include_str!("../src/tasks/task_runtime/store/queries.rs");
    let repository = include_str!("../src/tasks/task_runtime/business_tables/repository.rs");
    let service = include_str!("../src/scheduler/service.rs");
    let runner = include_str!("../src/scheduler/runner.rs");
    for (source, forbidden) in [
        (composition, "pending_removal"),
        (manual, "impl AppState"),
        (task_modules, "mod file_store"),
        (task_modules, "mod current_records"),
        (task_modules, "as file_shadow"),
        (task_modules, "as run_authority"),
        (task_modules, "as history_projection"),
        (TASK, "fn file_store("),
        (TASK, "trait TaskRuntimeShadow"),
        (query, "list_task_query_run_ids"),
        (query, "missing SQL header query"),
        (service, "DefinitionError::Unsupported) =>"),
        (service, "configure_legacy_notification"),
        (service, "params: ToolParameters"),
        (service, "fn set_enabled("),
        (service, "fn remove_definition("),
        (runner, "pub async fn new_scheduler_runner("),
        (runner, "pub fn build_occurrence_fire_fn("),
        (
            include_str!("../src/scheduler/mod.rs"),
            "mod definition_sqlite",
        ),
        (
            include_str!("../src/scheduler/binding.rs"),
            "struct BindingStore",
        ),
    ] {
        assert!(
            !source.contains(forbidden),
            "retired path returned: {forbidden}"
        );
    }
    assert!(manual.contains("impl ConversationService"));
    assert!(query.contains(".run_headers(query)"));
    assert!(repository.contains("rows::query_run_headers"));
    assert!(repository.contains("rows::unsettled_weixin_notification_runs"));
    assert!(service.contains(".compare_and_apply"));
    assert!(runner.contains("SchedulerRunner::new_with_sqlite_definitions"));
    assert!(runner.contains("CronRuntimeSource::Workspace"));
}
