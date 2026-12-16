//! EKO product-layer TaskRuntime.
//!
//! Interactive, background, scheduled, and pipeline work share the same
//! SQLite current-state Run、Goal、普通Todo与真实Agent调用生命周期。
//! 工作安排由主模型维护，运行owner不调度图节点。
//!
//! Run、Goal、真实输入/调用、操作回执与有界历史均沿原SQLite当前状态。
//! Framework独立可选DAG不由本模块注册或间接初始化。

pub mod boot_reconciler;
// SQLite current-state business tables + authority (TaskRuntime lane).
pub(crate) mod business_tables;
pub mod command_cells;
pub mod compact_context;
pub mod continuation;
pub mod event_rebuild;
pub mod executor;
// 同一SQL当前状态合同用于生产和集成，旧应用File/图后端已退役。
use current_records as file_shadow;
pub(crate) mod file_store;
use current_records as history_projection;
pub mod memory_bridge;
pub mod occurrence;
#[cfg(test)]
mod ordinary_command_cell_tests;
#[cfg(test)]
mod ordinary_read_tool_tests;
#[cfg(test)]
mod ordinary_tool_test_support;
#[cfg(test)]
mod ordinary_write_tool_tests;
#[cfg(test)]
pub(crate) mod project_environment_tests;
pub mod register;
pub mod restore_validation;
pub(crate) mod root_authority;
use current_records as run_authority;
mod current_records;
pub(crate) mod terminal_records;
pub use terminal_records::DirectRunResult;
pub mod settlement_evidence;
pub mod store;
pub mod task_tools;
#[cfg(test)]
mod terminal_records_tests;
pub(crate) mod turn_lifecycle;
pub mod types;
pub mod weixin_delivery;
// 显式角色隔离与GUI Git工具共享的宿主原语，不承担图调度。
pub mod worktree;

pub use boot_reconciler::TaskRunBootReconciler;
pub use command_cells::{
    CommandCellWatchSurfaceProjection, project_command_cell_watch_surface_event,
};
pub use executor::{
    EkoExecutionLimits, ExecError, ExecSink, ProcessExecutionResourceSnapshot, RunOutcome,
    TaskRunResumeLaunch, TaskRuntimeOperation, launch_task_run_resume,
    process_execution_resource_snapshot,
};
pub use memory_bridge::{
    MemoryEvent, MemoryPolicy, write_memory_candidate_dispatch, write_memory_candidate_settled,
};
pub use occurrence::{OccurrenceIdentity, OccurrenceRunRequest};
pub use register::register_run_tools_on_agent;
pub use settlement_evidence::{
    LateSuccessEvidence, SuccessEvidenceSettlement, classify_run_completion,
};
pub use store::{
    AbandonedRunSettlement, BootAutoResumeBlocker, BootAutoResumeDecision, BootAutoResumeOutcome,
    ProviderRetryDisposition, RunDriverReceiptOwner, RuntimeEventQuery, StoreError,
    TaskRunDriverShutdownError, TaskRuntimeStore,
};
pub use types::*;

pub mod agent_invocation_store;
pub mod work_arrangement;
pub use agent_invocation_store::{AgentInvocationPage, AgentInvocationStore};
pub use work_arrangement::{WorkArrangementStore, WorkTodo, WorkTodoPage};

pub(crate) mod task_delegation_scope;
pub use task_delegation_scope::{
    CapturedTaskHost, capture_task_delegation_scope, capture_task_execution_host,
    capture_task_invocation_resources,
};
