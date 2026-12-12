//! Storage commands: read-only projections the renderer can display.

use crate::storage::{self, AreaView, CleanupPreview, StorageOverview};

/// Reads storage without waiting for doctor.
#[tauri::command]
pub async fn storage_overview() -> Result<StorageOverview, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        storage::overview(&account).map_err(|error| error.to_string())
    })
    .await
}

/// Read area and scratch roots, optionally measuring missing sizes on the blocking pool.
#[tauri::command]
pub async fn storage_areas(measure_missing: bool) -> Result<Vec<AreaView>, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        storage::areas(&account, measure_missing).map_err(|error| error.to_string())
    })
    .await
}

/// Preview both policies from the read-only account.
#[tauri::command]
pub async fn storage_cleanup_preview() -> Result<CleanupPreview, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        storage::cleanup_preview(&account).map_err(|error| error.to_string())
    })
    .await
}
