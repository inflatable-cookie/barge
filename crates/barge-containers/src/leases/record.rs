//! Checkout lease-ID record files for `barge.lease` container labelling.
//!
//! Callers record the active lease ID in a checkout-scoped directory before
//! rendering Compose or starting a stack, so repeated applies and status reads
//! see the same `barge.lease` label. Writes publish atomically through a
//! same-directory temporary file and rename.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::environment::record_file;

use super::LeaseError;

/// Container label naming the Barge lease that reserves a stack's slot.
pub const BARGE_LEASE_LABEL: &str = "barge.lease";

/// Read the lease ID recorded for `(profile, project)` under `record_dir`.
///
/// Returns `None` when the inputs are invalid, the record file does not exist,
/// or its contents are not a valid lease ID. At a colliding environment JSON
/// path, JSON-shaped bytes remain environment data even when they pass the
/// lease-ID character check.
pub fn recorded_lease(record_dir: &Path, profile: &str, project: &str) -> Option<String> {
    let path = record_path(record_dir, profile, project)?;
    let bytes = match record_file::environment_entry_for_existing(&path).ok()? {
        Some(entry) => match record_file::read_lease_record(&path, &entry).ok()? {
            record_file::LeaseRecordState::Active(bytes)
            | record_file::LeaseRecordState::Legacy(bytes) => bytes,
            record_file::LeaseRecordState::Missing
            | record_file::LeaseRecordState::Cleared
            | record_file::LeaseRecordState::EnvironmentData => {
                return None;
            }
        },
        None => record_file::read_strict(&path, record_file::MAX_LEASE_RECORD_BYTES).ok()??,
    };
    let text = std::str::from_utf8(&bytes).ok()?;
    let id = text.trim();
    is_valid_lease_id(id).then(|| id.to_owned())
}

/// Record `id` for `(profile, project)` under `record_dir`, or clear the record
/// when `id` is `None`. Ordinary records and collision sidecars publish atomically;
/// environment gate and hold-lock files keep their original inode.
///
/// # Errors
///
/// Returns [`LeaseError::InvalidInput`] if `profile`, `project`, or `id`
/// contains path separators, traversal segments, or invalid characters.
/// Returns [`LeaseError::Io`] if preparing `record_dir`, publishing the
/// record, or removing it fails. Names that overlap the environment store use
/// the same project gate, preserving lock-file identities and existing state.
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
        let entry = record_file::environment_entry_for_existing(&path).map_err(|source| {
            LeaseError::Io {
                operation: "inspect lease record",
                path: Some(path.clone()),
                source,
            }
        })?;
        let gate_project = entry
            .as_ref()
            .map_or(project, record_file::EnvironmentEntry::project);
        let gate_name = format!("{gate_project}.lock");
        let remove = match entry.as_ref() {
            Some(entry) => record_file::remove_lease_under_admission(&path, entry),
            None => record_file::remove_under_admission(&path, OsStr::new(&gate_name)),
        };
        return remove.map_err(|source| LeaseError::Io {
            operation: "remove lease record",
            path: Some(path),
            source,
        });
    };
    let trimmed = id.trim();
    if !is_valid_lease_id(trimmed) {
        return Err(LeaseError::invalid_input(format!(
            "invalid Barge lease ID `{id}`"
        )));
    }
    record_file::ensure_directory_strict(record_dir).map_err(|source| LeaseError::Io {
        operation: "create lease record directory",
        path: Some(record_dir.to_path_buf()),
        source,
    })?;
    let entry =
        record_file::environment_entry_for_write(&path).map_err(|source| LeaseError::Io {
            operation: "classify lease record path",
            path: Some(path.clone()),
            source,
        })?;
    let gate_project = entry
        .as_ref()
        .map_or(project, record_file::EnvironmentEntry::project);
    let gate_name = format!("{gate_project}.lock");
    let admission = record_file::StoreAdmission::open_strict(&path, OsStr::new(&gate_name))
        .map_err(|source| LeaseError::Io {
            operation: "admit lease record store",
            path: Some(record_dir.to_path_buf()),
            source,
        })?;
    let publish = if let Some(entry) = entry.as_ref() {
        if matches!(entry, record_file::EnvironmentEntry::Holds(_)) {
            admission
                .ensure_entry_unlocked()
                .map_err(|source| LeaseError::Io {
                    operation: "admit colliding hold lock",
                    path: Some(path.clone()),
                    source,
                })?;
        }
        if matches!(entry, record_file::EnvironmentEntry::Record(_)) {
            let contains_environment_record =
                record_file::has_environment_json_record(&path, entry).map_err(|source| {
                    LeaseError::Io {
                        operation: "inspect colliding environment record",
                        path: Some(path.clone()),
                        source,
                    }
                })?;
            if contains_environment_record {
                return Err(LeaseError::Io {
                    operation: "preserve environment store entry",
                    path: Some(path),
                    source: std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "environment record path contains JSON data",
                    ),
                });
            }
            let state =
                record_file::read_lease_record(&path, entry).map_err(|source| LeaseError::Io {
                    operation: "read colliding lease record",
                    path: Some(path.clone()),
                    source,
                })?;
            debug_assert!(!matches!(
                state,
                record_file::LeaseRecordState::EnvironmentData
            ));
            if let record_file::LeaseRecordState::Legacy(bytes) = state {
                if !record_file::is_lease_id_record(&bytes) {
                    return Err(LeaseError::Io {
                        operation: "preserve environment store entry",
                        path: Some(path),
                        source: std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "environment record path contains non-lease data",
                        ),
                    });
                }
            }
        }
        record_file::publish_lease_record(&path, Some(trimmed.as_bytes()))
    } else {
        admission.publish(trimmed.as_bytes())
    };
    publish.map_err(|source| LeaseError::Io {
        operation: "publish lease record",
        path: Some(path),
        source,
    })?;
    Ok(())
}

/// Canonical publication path for `(profile, project)`, or `None` if either
/// segment is unsafe. Names that overlap the environment namespace use a
/// private sidecar path containing the plain lease ID. A pre-existing flat
/// collision record remains readable through [`recorded_lease`]; the sidecar
/// becomes its canonical path after the next write.
pub fn lease_record_path(record_dir: &Path, profile: &str, project: &str) -> Option<PathBuf> {
    let path = record_path(record_dir, profile, project)?;
    if path
        .file_name()
        .and_then(record_file::environment_entry)
        .is_some()
    {
        record_file::lease_sidecar_path(&path).ok()
    } else {
        Some(path)
    }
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
