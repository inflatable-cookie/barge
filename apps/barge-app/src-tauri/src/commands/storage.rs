//! Storage commands: read-only projections the renderer can display.

use crate::storage::{self, ScratchProjectView, StorageOverview};

/// Reads storage without waiting for doctor.
#[tauri::command]
pub async fn storage_overview() -> Result<StorageOverview, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        storage::overview(&account).map_err(|error| error.to_string())
    })
    .await
}

/// Fills in missing sizes on the blocking pool after the overview is visible.
#[tauri::command]
pub async fn storage_scratch_sizes() -> Result<Vec<ScratchProjectView>, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        storage::scratch_sizes(&account).map_err(|error| error.to_string())
    })
    .await
}
