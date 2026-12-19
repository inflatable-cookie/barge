//! Storage commands: read-only projections the renderer can display.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use barge::MaintainCancel;

use crate::storage::{self, AreaView, CleanupPreview, HousekeepingPreview, StorageOverview};

/// The one live housekeeping preview, so the renderer can cancel it when the
/// operator leaves the view or starts a fresh preview.
#[derive(Default)]
pub struct HousekeepingPreviewState {
    active: Mutex<Option<(u64, MaintainCancel)>>,
    next: AtomicU64,
}

impl HousekeepingPreviewState {
    fn begin(&self) -> (u64, MaintainCancel) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, previous)) = active.take() {
            previous.cancel();
        }
        let request = self.next.fetch_add(1, Ordering::SeqCst);
        let cancel = MaintainCancel::new();
        *active = Some((request, cancel.clone()));
        (request, cancel)
    }

    fn finish(&self, request: u64) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if active
            .as_ref()
            .is_some_and(|(current, _)| *current == request)
        {
            active.take();
        }
    }

    /// Cancel the active preview, if any. Safe to call on window destroy.
    pub fn cancel_active(&self) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, cancel)) = active.take() {
            cancel.cancel();
        }
    }
}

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

/// Preview prune results alone so they appear before the housekeeping dry run.
#[tauri::command]
pub async fn storage_cleanup_preview() -> Result<CleanupPreview, String> {
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        storage::cleanup_preview(&account).map_err(|error| error.to_string())
    })
    .await
}

/// Run the housekeeping dry run separately, cancellable by the next preview or
/// by `storage_cancel_housekeeping_preview`.
#[tauri::command]
pub async fn storage_housekeeping_preview(
    state: tauri::State<'_, HousekeepingPreviewState>,
) -> Result<HousekeepingPreview, String> {
    let (request, cancel) = state.begin();
    let task_cancel = cancel.clone();
    let result = super::blocking(move || {
        Ok(match barge::Barge::open_read_only() {
            Ok(account) => storage::housekeeping_preview(&account, &task_cancel),
            Err(error) => storage::PreviewPass::Failed {
                error: error.to_string(),
            },
        })
    })
    .await;
    state.finish(request);
    result
}

/// Stop the active housekeeping preview at its next bounded step.
#[tauri::command]
pub async fn storage_cancel_housekeeping_preview(
    state: tauri::State<'_, HousekeepingPreviewState>,
) -> Result<(), String> {
    state.cancel_active();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_preview_cancels_the_previous_and_ignores_its_finish() {
        let state = HousekeepingPreviewState::default();
        let (first, first_token) = state.begin();
        let (second, second_token) = state.begin();
        assert!(first_token.is_cancelled());
        assert!(!second_token.is_cancelled());
        state.finish(first);
        assert!(!second_token.is_cancelled());
        state.cancel_active();
        assert!(second_token.is_cancelled());
        state.finish(second);
    }

    #[test]
    fn finishing_the_current_preview_leaves_nothing_to_cancel() {
        let state = HousekeepingPreviewState::default();
        let (request, token) = state.begin();
        state.finish(request);
        state.cancel_active();
        assert!(!token.is_cancelled());
    }
}
