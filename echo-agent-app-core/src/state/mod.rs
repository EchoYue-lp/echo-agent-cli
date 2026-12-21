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
include!("app_state.rs");
include!("tests.rs");
#[cfg(test)]
include!("business_schema_tests.rs");
#[cfg(test)]
mod workspace_concurrency_tests;

#[cfg(test)]
pub(crate) mod background_history_tests;
