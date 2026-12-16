//! Tauri IPC command modules.
//!
//! Each module provides `#[tauri::command]` functions that:
//! - Deserialize parameters
//! - Call into `echo-agent-app-core` via `AppState`
//! - Convert errors to `IpcError`
//! - Return DTOs

pub mod analysis;
pub mod application_backup;
pub mod channels;
pub mod chat;
pub mod config;
pub mod conversations;
pub mod extensions;
pub mod files;
pub mod hooks;
pub mod mcp;
pub mod memory;
pub mod panels;
pub mod plugins;
mod product_data;
pub mod providers;
pub mod research;
pub mod scheduler;
pub mod session;
pub mod task_runtime;
pub mod tasks;
pub mod tool_executions;
pub mod tools;
pub mod workspace;
