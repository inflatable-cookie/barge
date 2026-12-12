//! Small helpers for tests: a private temporary directory that removes itself.
//!
//! The directory is created under `$TMPDIR` (falling back to the platform's
//! temporary directory), never in a home folder or at a drive root. Tests and
//! consumers' tests use it with [`crate::os::FakeOs`], so nothing touches a real
//! external drive.

use std::fs;
use std::io;
use std::ops::Deref;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A private temporary directory, removed when it is dropped.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Create a fresh directory named `barge-<label>-<unique>` under `$TMPDIR`.
    pub fn new(label: &str) -> io::Result<Self> {
        let base = std::env::var_os("TMPDIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = base.join(format!(
            "barge-{label}-{}-{nanos}-{unique}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    /// The directory itself.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A path inside the directory (not created).
    pub fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// A short alias for this directory, for Unix socket names, which have
    /// about a hundred bytes however deep `$TMPDIR` is.
    #[cfg(unix)]
    pub fn short_alias(&self) -> io::Result<ShortAlias> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = PathBuf::from(format!(
            "/tmp/barge-{}-{nanos}-{unique}",
            std::process::id()
        ));
        std::os::unix::fs::symlink(&self.path, &path)?;
        Ok(ShortAlias { path })
    }

    /// A path inside the directory, created as a folder.
    pub fn folder(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.child(name);
        fs::create_dir_all(&path)?;
        Ok(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Permission tests may unwind before restoring a directory's mode.
        // The owned-tree walk repairs permissions without following links.
        if fs::remove_dir_all(&self.path)
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        {
            let _ = crate::os::Tree::open(&self.path).and_then(crate::os::Tree::remove);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn temporary_directory_cleans_up_restricted_fixtures_on_panic() {
        let temp = TempDir::new("restricted-cleanup").unwrap();
        let path = temp.path().to_owned();
        let hidden = temp.folder("hidden").unwrap();
        fs::write(hidden.join("fixture"), b"payload").unwrap();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();

        let result = std::panic::catch_unwind(move || {
            let _temp = temp;
            panic!("fixture assertion failed");
        });

        assert!(result.is_err());
        assert!(!path.exists());
    }
}

/// A symlink in `/tmp` to a [`TempDir`], removed when it is dropped.
#[cfg(unix)]
#[derive(Debug)]
pub struct ShortAlias {
    path: PathBuf,
}

#[cfg(unix)]
impl ShortAlias {
    /// A path inside the aliased directory.
    pub fn child(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

#[cfg(unix)]
impl Drop for ShortAlias {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

thread_local! {
    static MAINTAIN_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a one-shot probe that runs when the next maintain pass starts, with
/// the maintenance lock held. A test uses it to stall the pass until the
/// watchdog fires, without real I/O stalls.
///
/// The probe fires once and is then removed.
pub fn set_maintain_probe(probe: Option<Box<dyn FnOnce()>>) {
    MAINTAIN_PROBE.with(|slot| *slot.borrow_mut() = probe);
}

/// Take the installed maintain probe, if any. Called once per pass.
pub fn take_maintain_probe() -> Option<Box<dyn FnOnce()>> {
    MAINTAIN_PROBE.with(|slot| slot.borrow_mut().take())
}

thread_local! {
    static MAINTAIN_FINALIZE_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a one-shot probe that runs when the next maintain pass reaches
/// finalization (after the pass, before the result is recorded), with the
/// maintenance lock held. A test uses it to stall finalization until the
/// watchdog fires, without real I/O stalls.
///
/// The probe fires once and is then removed.
pub fn set_maintain_finalize_probe(probe: Option<Box<dyn FnOnce()>>) {
    MAINTAIN_FINALIZE_PROBE.with(|slot| *slot.borrow_mut() = probe);
}

/// Take the installed maintain finalization probe, if any. Called once per pass.
pub fn take_maintain_finalize_probe() -> Option<Box<dyn FnOnce()>> {
    MAINTAIN_FINALIZE_PROBE.with(|slot| slot.borrow_mut().take())
}

thread_local! {
    static MAINTAIN_USAGE_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a one-shot probe at the start of maintenance's usage phase.
pub fn set_maintain_usage_probe(probe: Option<Box<dyn FnOnce()>>) {
    MAINTAIN_USAGE_PROBE.with(|slot| *slot.borrow_mut() = probe);
}

/// Take the installed usage probe.
pub fn take_maintain_usage_probe() -> Option<Box<dyn FnOnce()>> {
    MAINTAIN_USAGE_PROBE.with(|slot| slot.borrow_mut().take())
}

/// An exclusive advisory lock on a path, taken by [`hold_path_exclusive`].
///
/// Dropping it unlocks explicitly instead of merely closing the descriptor:
/// closing alone keeps the flock while a child another thread forked still
/// has its copy open before exec, so a later probe would read the path as
/// held past the drop.
#[derive(Debug)]
pub struct PathHold {
    file: fs::File,
}

impl PathHold {
    /// The locked descriptor.
    pub fn file(&self) -> &fs::File {
        &self.file
    }
}

impl Deref for PathHold {
    type Target = fs::File;

    fn deref(&self) -> &fs::File {
        &self.file
    }
}

impl AsRawFd for PathHold {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

impl AsFd for PathHold {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Drop for PathHold {
    fn drop(&mut self) {
        let _ = crate::os::unlock_file(&self.file);
    }
}

/// Acquire an exclusive advisory lock on a directory or lock file for testing holds.
pub fn hold_path_exclusive(path: &Path) -> crate::Result<PathHold> {
    let file = if path.is_dir() {
        crate::os::open_directory(path)
    } else {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }
    .map_err(|source| crate::Error::io("open", path, &source))?;
    if !crate::os::flock(&file, crate::Mode::Exclusive, false)? {
        return Err(crate::Error::refused(format!(
            "{} is already locked",
            path.display()
        )));
    }
    Ok(PathHold { file })
}
