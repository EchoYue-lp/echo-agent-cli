// The channel reply route holds a Weak<ChannelRuntime> whose type reaches back
// through AppState/SchedulerState; auto-trait Send evaluation needs a deeper
// limit than the default for this mutual reference chain.
#![recursion_limit = "256"]

pub(crate) mod agent_control;
pub(crate) mod agent_handle;
pub(crate) mod agent_pool;
pub(crate) mod agent_router;
pub(crate) mod analysis;
pub(crate) mod analysis_runtime;
pub(crate) mod application_backup;
pub(crate) mod attachments;
pub(crate) mod auto_memory;
pub(crate) mod channel_delivery;
pub(crate) mod chat_driver;
pub(crate) mod chat_event_log;
pub(crate) mod chat_preview;
pub(crate) mod chat_resources;
pub(crate) mod config;
pub(crate) mod config_discovery;
pub(crate) mod config_watcher;
pub(crate) mod context_window;
pub(crate) mod conversation_archive;
pub(crate) mod conversation_deletion;
pub(crate) mod conversation_input;
pub(crate) mod conversation_projection;
pub(crate) mod data_root;
pub(crate) mod delegation_scope;
pub(crate) mod developer_commands;
pub(crate) mod diff;
pub(crate) mod domain_plugin;
pub(crate) mod error;
pub(crate) mod evolution;
pub(crate) mod export;
pub(crate) mod extension_commands;
pub(crate) mod extension_control;
#[cfg(test)]
mod f6_contracts;
pub(crate) mod foreground_turn;
pub(crate) mod hitl;
pub(crate) mod hook_config_loader;
pub(crate) mod infra;
pub(crate) mod instruction_provider;
pub(crate) mod managed_conversation;
pub(crate) mod managed_runtime_identity;
pub(crate) mod manual_compression;
pub(crate) mod mcp_config_runtime;
pub(crate) mod model_config;
#[cfg(feature = "channels")]
pub(crate) mod notifications;
pub(crate) mod observability;
pub(crate) mod output;
pub(crate) mod permission;
mod plugin_components;
pub(crate) mod plugin_runtime;
pub(crate) mod prepared_turn;
pub(crate) mod product_data_io;
pub(crate) mod profiles;
pub(crate) mod project;
pub(crate) mod prompt_contract;
pub(crate) mod reflection;
pub(crate) mod research;
pub(crate) mod research_connectors;
pub(crate) mod research_tool;
pub(crate) mod run_driver;
pub(crate) mod scheduler;
pub(crate) mod side_conversation;
pub(crate) mod skills_hub;
pub(crate) mod state;
pub(crate) mod structured_extraction;
pub(crate) mod subagent_event_projection;
pub(crate) mod subagent_loader;
pub(crate) mod subagent_policy;
pub(crate) mod subagent_prompt;
pub(crate) mod tasks;
pub(crate) mod terminal;
pub(crate) mod tool_assembly;
pub(crate) mod tool_control;
pub(crate) mod tool_execution;
pub(crate) mod tool_execution_projection;
pub(crate) mod tool_exposure;
pub(crate) mod turn_context;
pub(crate) mod types;
pub(crate) mod unified_memory;
pub(crate) mod utils;
pub(crate) mod webhook;
#[cfg(feature = "channels")]
mod weixin_cron;
pub(crate) mod workspace;
pub(crate) mod workspace_routing;

pub(crate) mod runtime;

/// Stable application-facing facade.
///
/// Surface crates should import through this module. The child modules are
/// compatibility views over the single app-core implementations; they do not
/// own state, persistence, scheduling, or publication logic.
pub mod api;

#[cfg(feature = "channels")]
pub(crate) mod channel_runtime;
pub(crate) mod text_commands;

/// 仅供独立集成测试复用原历史用例；不暴露应用内部类型或稳定产品 API。
#[cfg(feature = "test-utils")]
#[doc(hidden)]
pub mod test_utils {
    /// Get the current persisted workspace owner through normal application opening.
    pub fn open_workspace_database(
        workspace: &crate::workspace::Workspace,
    ) -> anyhow::Result<echo_agent::sqlite::SqliteDatabase> {
        let identity = crate::workspace::WorkspaceIoIdentity::workspace(workspace);
        crate::state::sqlite::open_workspace_database_in(
            &crate::workspace::layout::WorkspaceLayout::state_dir(&workspace.root),
            &identity,
        )
    }

    /// Compose the compact transcript with the same application business schema as a host.
    pub fn compact_global_stores(
        root: &std::path::Path,
    ) -> anyhow::Result<(
        std::sync::Arc<dyn echo_agent::memory::ConversationStore>,
        std::sync::Arc<dyn echo_agent::state::RuntimeStateStore>,
    )> {
        Ok((
            crate::infra::create_conversation_store_in(root)?,
            crate::infra::create_runtime_state_store_in(root)?,
        ))
    }

    /// root 由测试 wrapper 创建并保有至原用例完成。
    pub fn native_presentation_retention(root: &std::path::Path) -> Result<(), String> {
        crate::chat_event_log::run_native_presentation_retention_case(root)
    }

    /// root 由测试 wrapper 创建并保有至原用例完成。
    pub fn native_usage_retention(root: &std::path::Path) -> Result<(), String> {
        crate::chat_event_log::run_native_usage_retention_case(root)
    }
}
