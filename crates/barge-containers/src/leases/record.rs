//! Checkout lease-ID record files for `barge.lease` container labelling.
//!
//! Callers record the active lease ID in a checkout-scoped directory before
//! rendering Compose or starting a stack, so repeated applies and status reads
//! see the same `barge.lease` label. Writes publish atomically through a
//! same-directory temporary file and rename.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use super::LeaseError;

/// Container label naming the Barge lease that reserves a stack's slot.
pub const BARGE_LEASE_LABEL: &str = "barge.lease";

/// Read the lease ID recorded for `(profile, project)` under `record_dir`.
///
/// Returns `None` when the inputs are invalid, the record file does not exist,
/// or the file contents are not a valid lease ID.
pub fn recorded_lease(record_dir: &Path, profile: &str, project: &str) -> Option<String> {
    let path = record_path(record_dir, profile, project)?;
    let text = fs::read_to_string(path).ok()?;
    let id = text.trim();
    is_valid_lease_id(id).then(|| id.to_owned())
}

/// Atomically record `id` for `(profile, project)` under `record_dir`, or clear
/// the record when `id` is `None`.
///
/// # Errors
///
/// Returns [`LeaseError::InvalidInput`] if `profile`, `project`, or `id`
/// contains path separators, traversal segments, or invalid characters.
/// Returns [`LeaseError::Io`] if creating `record_dir`, publishing the record,
/// or removing it fails.
pub fn record_lease(
    record_dir: &Path,
    profile: &str,
    project: &str,
    id: Option<&str>,
) -> Result<(), LeaseError> {
    let path = record_path(record_dir, profile, project).ok_or_else(|| {
        LeaseError::invalid_input(format!(
            "cannot record a Barge lease for `{profile}/{project}`"
        ))
    })?;
    let Some(id) = id else {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(LeaseError::Io {
                operation: "remove lease record",
                path: Some(path),
                source,
            }),
        };
    };
    let trimmed = id.trim();
    if !is_valid_lease_id(trimmed) {
        return Err(LeaseError::invalid_input(format!(
            "invalid Barge lease ID `{id}`"
        )));
    }
    fs::create_dir_all(record_dir).map_err(|source| LeaseError::Io {
        operation: "create lease record directory",
        path: Some(record_dir.to_path_buf()),
        source,
    })?;
    let mut temp = NamedTempFile::new_in(record_dir).map_err(|source| LeaseError::Io {
        operation: "create temporary lease record",
        path: Some(record_dir.to_path_buf()),
        source,
    })?;
    temp.write_all(trimmed.as_bytes())
        .and_then(|()| temp.flush())
        .map_err(|source| LeaseError::Io {
            operation: "write temporary lease record",
            path: Some(path.clone()),
            source,
        })?;
    temp.persist(&path).map_err(|error| LeaseError::Io {
        operation: "publish lease record",
        path: Some(path),
        source: error.error,
    })?;
    Ok(())
}

/// Path of the lease-ID record file for `(profile, project)` under `record_dir`,
/// or `None` if either segment is unsafe.
pub fn lease_record_path(record_dir: &Path, profile: &str, project: &str) -> Option<PathBuf> {
    record_path(record_dir, profile, project)
}

fn record_path(record_dir: &Path, profile: &str, project: &str) -> Option<PathBuf> {
    if !is_safe_segment(profile) || !is_safe_segment(project) {
        return None;
    }
    Some(record_dir.join(format!("{profile}.{project}")))
}

fn is_safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains(['/', '\\', '\0'])
        && !value.contains("..")
}

fn is_valid_lease_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}
