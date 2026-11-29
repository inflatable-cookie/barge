//! Collection of a remote run's declared outputs once its command has ended.
//!
//! Each file is resolved inside the work tree, opened without following a
//! symlink, and must be a regular file. Its bytes are copied into the run's
//! retained record while they are hashed. A file that cannot be collected gets
//! a per-file status; the run's own outcome never changes.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind as IoErrorKind, Read, Write};
use std::path::Path;

use barge::run::{OutputRecord, OutputSpec, OutputStatus};
use barge_machine::auth;
use sha2::{Digest, Sha256};

use crate::runs::logs::LogStore;

const COPY_CHUNK: usize = 64 * 1024;

/// The result of trying one declared output.
enum Attempt {
    Collected {
        bytes: u64,
        sha256: String,
    },
    Failed(OutputStatus),
    /// The run's total cap was the limit this file ran into.
    OverTotal,
}

/// Collects every declared output from `checkout`, in declaration order.
/// Once a file would take the running total past `total_max_bytes`, that file
/// and every later one are `too_large`.
pub(crate) fn collect(
    store: &LogStore,
    request_id: &str,
    checkout: &Path,
    specs: &[OutputSpec],
    total_max_bytes: u64,
) -> Vec<OutputRecord> {
    let mut remaining = total_max_bytes;
    let mut exhausted = false;
    specs
        .iter()
        .enumerate()
        .map(|(index, spec)| {
            let attempt = if exhausted {
                Attempt::OverTotal
            } else {
                copy_one(store, request_id, index, checkout, spec, remaining)
            };
            match attempt {
                Attempt::Collected { bytes, sha256 } => {
                    remaining = remaining.saturating_sub(bytes);
                    record(&spec.path, OutputStatus::Collected, Some((bytes, sha256)))
                }
                Attempt::Failed(status) => record(&spec.path, status, None),
                Attempt::OverTotal => {
                    exhausted = true;
                    record(&spec.path, OutputStatus::TooLarge, None)
                }
            }
        })
        .collect()
}

/// A record with its size and digest only when the file was collected.
fn record(path: &str, status: OutputStatus, collected: Option<(u64, String)>) -> OutputRecord {
    let (bytes, sha256) = match collected {
        Some((bytes, sha256)) => (Some(bytes), Some(sha256)),
        None => (None, None),
    };
    OutputRecord {
        path: path.to_owned(),
        status,
        bytes,
        sha256,
    }
}

fn copy_one(
    store: &LogStore,
    request_id: &str,
    index: usize,
    checkout: &Path,
    spec: &OutputSpec,
    remaining: u64,
) -> Attempt {
    let (source, metadata) = match open_source(checkout, &spec.path) {
        Ok(opened) => opened,
        Err(status) => return Attempt::Failed(status),
    };
    let limit = spec.max_bytes.min(remaining);
    if metadata.len() > limit {
        return over_limit(spec, remaining);
    }
    let Ok(target) = store.create_output(request_id, index) else {
        return Attempt::Failed(OutputStatus::Unreadable);
    };
    match copy_hashed(source, target, limit) {
        Ok((bytes, sha256)) => Attempt::Collected { bytes, sha256 },
        Err(CopyError::Overflow) => {
            store.remove_output(request_id, index);
            over_limit(spec, remaining)
        }
        Err(CopyError::Io) => {
            store.remove_output(request_id, index);
            Attempt::Failed(OutputStatus::Unreadable)
        }
    }
}

/// Which cap a file ran into: its own, or what the run had left in total.
fn over_limit(spec: &OutputSpec, remaining: u64) -> Attempt {
    if spec.max_bytes <= remaining {
        Attempt::Failed(OutputStatus::TooLarge)
    } else {
        Attempt::OverTotal
    }
}

enum CopyError {
    /// More bytes than the limit, so the file grew after it was measured.
    Overflow,
    Io,
}

/// Copies `source` into `target`, stopping with `Overflow` before writing any
/// byte past `limit`. Returns the byte count and `sha256:` digest.
fn copy_hashed(
    mut source: impl Read,
    mut target: impl Write,
    limit: u64,
) -> std::result::Result<(u64, String), CopyError> {
    let mut hasher = Sha256::new();
    let mut copied = 0_u64;
    let mut chunk = vec![0_u8; COPY_CHUNK];
    loop {
        let read = source.read(&mut chunk).map_err(|_| CopyError::Io)?;
        if read == 0 {
            break;
        }
        if copied.saturating_add(read as u64) > limit {
            return Err(CopyError::Overflow);
        }
        hasher.update(&chunk[..read]);
        target
            .write_all(&chunk[..read])
            .map_err(|_| CopyError::Io)?;
        copied += read as u64;
    }
    target.flush().map_err(|_| CopyError::Io)?;
    Ok((copied, format!("sha256:{}", auth::hex(&hasher.finalize()))))
}

/// Resolves `relative` inside `checkout` and opens it as a regular file. The
/// parent is canonicalised and must stay inside the tree; the final component
/// is never followed, and what is opened is checked again through its own
/// descriptor. The command has ended, so nothing else writes the tree.
fn open_source(checkout: &Path, relative: &str) -> Result<(File, Metadata), OutputStatus> {
    let relative = Path::new(relative);
    let Some(name) = relative.file_name() else {
        return Err(OutputStatus::OutsideTree);
    };
    let root = fs::canonicalize(checkout).map_err(|error| status_for(&error))?;
    let parent = fs::canonicalize(root.join(relative.parent().unwrap_or(Path::new(""))))
        .map_err(|error| status_for(&error))?;
    if !parent.starts_with(&root) {
        return Err(OutputStatus::OutsideTree);
    }

    let candidate = parent.join(name);
    let link = fs::symlink_metadata(&candidate).map_err(|error| status_for(&error))?;
    if link.file_type().is_symlink() {
        // Never followed: a symlink is judged by where it points.
        return Err(match fs::canonicalize(&candidate) {
            Ok(target) if target.starts_with(&root) => OutputStatus::NotRegular,
            Ok(_) => OutputStatus::OutsideTree,
            Err(error) => status_for(&error),
        });
    }
    if !link.is_file() {
        return Err(OutputStatus::NotRegular);
    }

    let file = open_no_follow(&candidate).map_err(|error| {
        if error.raw_os_error() == Some(libc::ELOOP) {
            OutputStatus::NotRegular
        } else {
            status_for(&error)
        }
    })?;
    let metadata = file.metadata().map_err(|error| status_for(&error))?;
    if !metadata.is_file() {
        return Err(OutputStatus::NotRegular);
    }
    Ok((file, metadata))
}

/// A path that does not exist is `missing`. Any other failure to read it is
/// `unreadable`.
fn status_for(error: &io::Error) -> OutputStatus {
    match error.kind() {
        IoErrorKind::NotFound | IoErrorKind::NotADirectory => OutputStatus::Missing,
        _ => OutputStatus::Unreadable,
    }
}

/// Opens without following a final symlink. `O_NONBLOCK` keeps a FIFO that
/// appeared after the check from stalling the executor; `metadata` rejects it.
#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_hit_while_copying_is_an_overflow_not_a_partial_copy() {
        let mut target = Vec::new();
        let result = copy_hashed(&b"0123456789"[..], &mut target, 4);
        assert!(matches!(result, Err(CopyError::Overflow)));
        assert!(target.len() <= 4, "never writes past the limit");

        let (bytes, digest) = copy_hashed(&b"abc"[..], &mut target, 3).ok().unwrap();
        assert_eq!(bytes, 3);
        assert_eq!(
            digest,
            format!("sha256:{}", auth::hex(&Sha256::digest(b"abc")))
        );
    }

    #[test]
    fn a_missing_path_is_missing_and_other_failures_are_unreadable() {
        let missing = io::Error::from(IoErrorKind::NotFound);
        assert_eq!(status_for(&missing), OutputStatus::Missing);
        let denied = io::Error::from(IoErrorKind::PermissionDenied);
        assert_eq!(status_for(&denied), OutputStatus::Unreadable);
    }
}
