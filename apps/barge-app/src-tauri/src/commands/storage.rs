//! Storage commands: read-only projections the renderer can display.

use crate::storage::{overview, StorageOverview};

/// Reads storage without waiting for doctor.
#[tauri::command]
pub async fn storage_overview() -> Result<StorageOverview, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        overview(&account).map_err(|error| error.to_string())
    })
    .await
}
