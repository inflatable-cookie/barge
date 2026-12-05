//! Cooperative advisory locks for Colima profile lifecycle operations.
//!
//! Callers supply the lock directory (for example, Effigy's
//! `<colima_home>/.effigy-profile-locks/`) so old and new consumers serialise
//! on the exact same lock file and `flock(2)` semantics.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use super::{Colima, ColimaError};
use crate::Error;

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Held shared advisory lock guarding a profile during workload activation.
/// Dropping the guard releases the lock and closes the descriptor.
#[must_use = "hold the guard until workload activation is complete"]
pub struct ColimaProfileBringupGuard {
    lock: Option<ProfileLock>,
}

impl Colima {
    pub(super) fn exclusive_profile_lock(
        &self,
        profile: &str,
        operation: &'static str,
    ) -> Result<Option<ProfileLock>, ColimaError> {
        let Some(dir) = self.lock_dir() else {
            return Ok(None);
        };
        let lock =
            ProfileLock::try_acquire_exclusive(dir, profile)?.ok_or_else(|| ColimaError::Busy {
                operation,
                profile: profile.to_owned(),
            })?;
        Ok(Some(lock))
    }
}

impl fmt::Debug for ColimaProfileBringupGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ColimaProfileBringupGuard")
            .field("locked", &self.lock.is_some())
            .finish()
    }
}

impl ColimaProfileBringupGuard {
    /// An unlocked guard, returned when no lock directory is configured.
    pub(super) fn empty() -> Self {
        Self { lock: None }
    }

    /// Whether this guard holds an active advisory lock.
    pub fn is_locked(&self) -> bool {
        self.lock.is_some()
    }
}

/// An owned advisory `flock` on one profile's lifecycle lock file.
pub(super) struct ProfileLock {
    file: File,
}

#[cfg(all(test, target_os = "macos"))]
thread_local! {
    pub(super) static SHARED_LOCK_CONTENDED: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::Cell::new(None) };
}

impl ProfileLock {
    /// Block until a shared lock on `profile` is acquired.
    pub(super) fn acquire_shared(lock_dir: &Path, profile: &str) -> Result<Self, ColimaError> {
        const OP: &str = "acquire Colima profile shared lock";
        let file = open_lock_file(lock_dir, profile)?;
        #[cfg(all(test, target_os = "macos"))]
        if let Some(contended) = SHARED_LOCK_CONTENDED.take() {
            match flock_retry(&file, libc::LOCK_SH | libc::LOCK_NB, OP) {
                Ok(()) => return Ok(Self { file }),
                Err(ColimaError::Engine(Error::Io { source, .. }))
                    if source.kind() == io::ErrorKind::WouldBlock =>
                {
                    let _ = contended.send(());
                }
                Err(error) => return Err(error),
            }
        }
        flock_retry(&file, libc::LOCK_SH, OP)?;
        Ok(Self { file })
    }

    /// Attempt a non-blocking exclusive lock on `profile`. Returns `Ok(None)`
    /// when another caller holds a shared or exclusive lock.
    pub(super) fn try_acquire_exclusive(
        lock_dir: &Path,
        profile: &str,
    ) -> Result<Option<Self>, ColimaError> {
        let file = open_lock_file(lock_dir, profile)?;
        loop {
            // SAFETY: `flock` operates on an owned open file descriptor and
            // plain integer flags.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Some(Self { file }));
            }
            let source = io::Error::last_os_error();
            if source.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if source.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(ColimaError::Engine(Error::Io {
                operation: "acquire Colima profile exclusive lock",
                source,
            }));
        }
    }

    /// Atomically downgrade an exclusive lock to a shared lock on the same
    /// open descriptor.
    pub(super) fn downgrade_to_shared(self) -> Result<Self, ColimaError> {
        flock_retry(
            &self.file,
            libc::LOCK_SH,
            "downgrade Colima profile lock to shared",
        )?;
        Ok(self)
    }

    /// Convert the held shared lock into a caller-owned bring-up guard.
    pub(super) fn into_guard(self) -> ColimaProfileBringupGuard {
        ColimaProfileBringupGuard { lock: Some(self) }
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // A concurrent fork can inherit the descriptor until it execs even
        // with CLOEXEC. Unlock the shared open file description now so that an
        // inherited copy cannot keep the lifecycle lock busy after we return.
        let _ = flock_retry(&self.file, libc::LOCK_UN, "release Colima profile lock");
    }
}

/// The advisory lock file path for `profile` inside `lock_dir`.
///
/// Plain safe names (`[A-Za-z0-9-_]+`, not starting with `.`) map directly to
/// `<profile>.lock`. Every other name maps to `<sanitized>-<fnv1a64:016x>.lock`
/// so old Effigy and Barge serialise on the exact same file.
pub fn colima_profile_lock_path(lock_dir: &Path, profile: &str) -> PathBuf {
    let is_plain_safe = !profile.is_empty()
        && profile != "."
        && profile != ".."
        && !profile.starts_with('.')
        && profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    let filename = if is_plain_safe {
        format!("{profile}.lock")
    } else {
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
        let mut hash = FNV1A_OFFSET_BASIS;
        for &byte in profile.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV1A_PRIME);
        }
        format!("{stem}-{hash:016x}.lock")
    };
    lock_dir.join(filename)
}

fn open_lock_file(lock_dir: &Path, profile: &str) -> Result<File, ColimaError> {
    let path = colima_profile_lock_path(lock_dir, profile);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| {
            ColimaError::Engine(Error::Io {
                operation: "create Colima profile lock directory",
                source,
            })
        })?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|source| {
            ColimaError::Engine(Error::Io {
                operation: "open Colima profile lock file",
                source,
            })
        })
}

fn flock_retry(
    file: &File,
    operation: libc::c_int,
    label: &'static str,
) -> Result<(), ColimaError> {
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
        return Err(ColimaError::Engine(Error::Io {
            operation: label,
            source,
        }));
    }
}

#[cfg(test)]
#[test]
fn dropping_guard_unlocks_even_while_a_copy_of_the_descriptor_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let lock = ProfileLock::acquire_shared(dir.path(), "dev").unwrap();
    let inherited = lock.file.try_clone().unwrap();
    let guard = lock.into_guard();
    assert!(ProfileLock::try_acquire_exclusive(dir.path(), "dev")
        .unwrap()
        .is_none());
    drop(guard);
    assert!(ProfileLock::try_acquire_exclusive(dir.path(), "dev")
        .unwrap()
        .is_some());
    drop(inherited);
}
