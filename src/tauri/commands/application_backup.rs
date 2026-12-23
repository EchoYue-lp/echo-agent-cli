use std::path::PathBuf;

use crate::tauri::error::IpcError;
use crate::tauri::state::TauriState;
use echo_agent_app_core::api::application_backup;

/// Create one consistent application-data package from the captured workspace.
#[tauri::command]
pub async fn create_application_backup(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    workspace_generation: String,
    destination: PathBuf,
) -> Result<String, IpcError> {
    let control = state
        .app_state
        .workspace_access()
        .workspace_control_for_generation(&workspace_id, &workspace_generation)
        .await
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    let runtime = control.runtime().clone();
    let created = state
        .app_state
        .session
        .product_data_io
        .run("create captured application backup", move || {
            application_backup::create_application_backup(&runtime, destination)
        })
        .await
        .map_err(super::product_data::blocking_error)?
        .map_err(|error| IpcError::Validation(error.to_string()))?;
    Ok(created.display().to_string())
}

/// Restore a verified package into a new, unoccupied application-data root.
#[tauri::command]
pub async fn restore_application_backup(
    state: tauri::State<'_, TauriState>,
    package_root: PathBuf,
    destination_root: PathBuf,
) -> Result<application_backup::ApplicationBackupRestore, IpcError> {
    state
        .app_state
        .session
        .product_data_io
        .run("restore application backup to new root", move || {
            application_backup::restore_application_backup(package_root, destination_root)
        })
        .await
        .map_err(super::product_data::blocking_error)?
        .map_err(|error| IpcError::Validation(format!("{error:#}")))
}
