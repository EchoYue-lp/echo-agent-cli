pub(crate) mod business_authority;
pub(crate) mod business_schema;
pub(crate) mod content_inventory;
mod runtime;
pub(crate) mod transcript;
pub use business_schema::{
    inspect_run_component_file, validate_run_component, validate_run_component_file,
};
pub use runtime::{Checkpoint, CheckpointOutcome, CheckpointWrite, RuntimeStore};
pub use transcript::{HistoryPage, HistoryRow, TextChunk, TranscriptStore};
pub(crate) mod agent_control;
pub(crate) mod composition;
pub(crate) mod shutdown;
pub(crate) mod sqlite;
pub(crate) mod workspace_service;

include!("config.rs");
include!("workspace.rs");
mod model_config_service;
pub use model_config_service::ModelConfigService;
mod conversation_service;
pub use conversation_service::ConversationService;
mod agent_directory;
pub use agent_directory::AgentDirectory;
mod agent_delivery;
pub use agent_delivery::AgentDeliveryService;
mod workspace_transition;
pub use workspace_transition::WorkspaceService;
mod task_runtime_service;
pub use task_runtime_service::TaskRuntimeService;
mod tool_settings;
pub use tool_settings::ToolSettings;
mod extension_access;
pub use extension_access::ExtensionAccess;
mod agent_control_ops;
use agent_control_ops::AppStateAgentControlOps;
#[cfg(test)]
use agent_delivery::wait_for_live_delivery_or_shutdown;
#[cfg(test)]
use model_config_service::prepare_model_mutation;
pub use workspace_service::WorkspaceAccess;
include!("app_state.rs");
include!("tests.rs");
#[cfg(test)]
include!("business_schema_tests.rs");
#[cfg(test)]
mod workspace_concurrency_tests;

#[cfg(test)]
pub(crate) mod background_history_tests;
