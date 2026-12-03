//! Per-profile advisory file locks serialising container lease sweeps.
//!
//! By default, lock files live under `<barge.state_dir()>/container-sweep-locks/`.
//! Callers migrating from another lock directory can supply an override through
//! [`super::SweepOptions::with_lock_dir`] or [`super::LeaseAcquireOptions::with_lock_dir`].

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use super::LeaseError;

/// Default subdirectory under `barge.state_dir()` for per-profile sweep locks.
pub const DEFAULT_SWEEP_LOCKS_DIR: &str = "container-sweep-locks";

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Acquisition mode for a per-profile advisory sweep lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SweepLockMode {
    /// Attempt a non-blocking exclusive lock, returning `Ok(None)` when held.
    TryLock,
    /// Block until the exclusive lock is acquired.
    Blocking,
}

/// Held exclusive advisory file lock serialising sweeps for one profile.
///
/// Dropping the guard unlocks the open file description and closes it.
#[must_use = "hold the sweep lock until the sweep finishes"]
pub struct ProfileSweepLock {
    file: File,
    path: PathBuf,
}

impl fmt::Debug for ProfileSweepLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProfileSweepLock")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ProfileSweepLock {
    /// Path of the held lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ProfileSweepLock {
    fn drop(&mut self) {
        // A concurrent fork can inherit the descriptor until exec even with
        // CLOEXEC; unlock the open file description explicitly on drop.
        let _ = flock_retry(&self.file, libc::LOCK_UN);
    }
}

/// Default lock directory for `state_dir`: `<state_dir>/container-sweep-locks`.
pub fn default_sweep_lock_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(DEFAULT_SWEEP_LOCKS_DIR)
}

/// Path of the advisory sweep lock file for `profile` inside `lock_dir`.
///
/// Plain safe names (`[A-Za-z0-9-_.]+`, not `.`, `..`, or starting with `.`)
/// map directly to `<profile>.lock`. Every other name maps to
/// `<sanitized>-<fnv1a64:016x>.lock`.
pub fn profile_sweep_lock_path(lock_dir: &Path, profile: &str) -> PathBuf {
    lock_dir.join(sanitize_profile_lock_filename(profile))
}

/// Acquire the exclusive advisory sweep lock for `profile` in `lock_dir`.
///
/// Returns `Ok(None)` when `mode` is [`SweepLockMode::TryLock`] and another
/// sweeper currently holds the lock.
///
/// # Errors
///
/// Returns [`LeaseError::Io`] if the lock directory cannot be created, the lock
/// file cannot be opened, or `flock(2)` fails.
pub fn acquire_profile_sweep_lock(
    lock_dir: &Path,
    profile: &str,
    mode: SweepLockMode,
) -> Result<Option<ProfileSweepLock>, LeaseError> {
    let lock_path = profile_sweep_lock_path(lock_dir, profile);
    let Some(parent) = lock_path.parent() else {
        return Err(LeaseError::invalid_input(format!(
            "invalid sweep lock path `{}`",
            lock_path.display()
        )));
    };
    fs::create_dir_all(parent).map_err(|source| LeaseError::Io {
        operation: "create sweep lock directory",
        path: Some(parent.to_path_buf()),
        source,
    })?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| LeaseError::Io {
            operation: "open sweep lock",
            path: Some(lock_path.clone()),
            source,
        })?;
    match mode {
        SweepLockMode::TryLock => loop {
            // SAFETY: `flock` operates on an owned open file descriptor and
            // plain integer flags.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Some(ProfileSweepLock {
                    file,
                    path: lock_path,
                }));
            }
            let source = io::Error::last_os_error();
            if source.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if source.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(LeaseError::Io {
                operation: "try-lock sweep lock",
                path: Some(lock_path),
                source,
            });
        },
        SweepLockMode::Blocking => {
            flock_retry(&file, libc::LOCK_EX).map_err(|source| LeaseError::Io {
                operation: "lock sweep lock",
                path: Some(lock_path.clone()),
                source,
            })?;
            Ok(Some(ProfileSweepLock {
                file,
                path: lock_path,
            }))
        }
    }
}

pub(super) fn resolve_lock_dir(state_dir: &Path, override_dir: Option<&Path>) -> PathBuf {
    match override_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_sweep_lock_dir(state_dir),
    }
}

fn sanitize_profile_lock_filename(profile: &str) -> String {
    let is_plain_safe = !profile.is_empty()
        && profile != "."
        && profile != ".."
        && !profile.starts_with('.')
        && profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if is_plain_safe {
        return format!("{profile}.lock");
    }
    let sanitized: String = profile
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let stem = if sanitized.is_empty() {
        "profile".to_owned()
    } else {
        sanitized
    };
    format!("{stem}-{:016x}.lock", fnv1a_64(profile.as_bytes()))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

fn flock_retry(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: `flock` operates on an owned open file descriptor and plain
        // integer flags.
        let result = unsafe { libc::flock(file.as_raw_fd(), operation) };
        if result == 0 {
            return Ok(());
        }
        let source = io::Error::last_os_error();
        if source.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(source);
    }
}
