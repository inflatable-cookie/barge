//! File-backed state and the admission seam for callers with existing custody.

use std::ffi::OsStr;
use std::fmt::Debug;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;

use super::record::SCHEMA;
use super::record_file::{self, Directory, Publish};
use super::{AttachMode, EnvironmentRecord, HolderId, Scope};

const MAX_RECORD_BYTES: usize = 256 * 1024;

/// A scoped shared hold. It must keep its reservation for its entire lifetime.
///
/// Release can drop this guard under admission. Its destructor must not
/// reacquire that admission lock.
pub trait HoldGuard: Debug + Send {}

/// Exclusive transition admission, also serializing acquisitions and releases
/// of holds. A caller with an existing state store implements this atop its
/// original gate and attachment authority.
pub trait StateGuard<'state>: Debug {
    /// Read the current record under admission.
    fn read(&self) -> io::Result<Option<EnvironmentRecord>>;

    /// Report any protective holder, including interrupted holders that have
    /// yet to settle. If holder state is unavailable, return an error.
    fn held(&self) -> io::Result<bool>;

    /// Atomically publish a record under admission.
    fn write(&mut self, record: &EnvironmentRecord) -> io::Result<()>;

    /// Create a shared hold that can outlive transition admission.
    ///
    /// Return [`io::ErrorKind::WouldBlock`] on contention.
    fn hold(&mut self) -> io::Result<Box<dyn HoldGuard + 'state>>;

    /// Attach an identified holder. The default uses an anonymous shared hold;
    /// stores requiring custody semantics must implement this method.
    fn hold_identified(
        &mut self,
        _holder: &HolderId,
        _mode: AttachMode,
    ) -> io::Result<Box<dyn HoldGuard + 'state>> {
        self.hold()
    }

    /// Release a named holder for recovery. Return whether it existed.
    /// A released guard must not remove a later holder with the same identity
    /// when dropped. Unsupported stores return an error.
    fn release_identified(&mut self, _holder: &HolderId) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "identified release is unsupported",
        ))
    }
}

/// Environment custody and persistence, keyed by a resolved scope.
///
/// All users of one backend project must share admission and holder authority.
/// An adapter for existing state must use the existing gate even for an absent
/// row. A file store in a different directory cannot observe another store's
/// holds.
pub trait EnvironmentState: Debug + Sync {
    /// Read the record without creating state. Unreadable differs from absent.
    fn read(&self, scope: &Scope) -> io::Result<Option<EnvironmentRecord>>;

    /// Observe holders or a transition without creating state.
    fn busy(&self, scope: &Scope) -> io::Result<bool>;

    /// Take exclusive admission without waiting. `None` means it is busy.
    fn try_lock(&self, scope: &Scope) -> io::Result<Option<Box<dyn StateGuard<'_> + '_>>>;
}

/// Atomic JSON records and cooperative file locks in a caller-owned directory.
///
/// Use the same directory for every caller of a backend project, and a separate
/// directory when project names can repeat on different backends. Lock files
/// stay in place even after retirement.
#[derive(Debug, Clone)]
pub struct RecordStore {
    directory: PathBuf,
    prior_schema: Option<String>,
}

impl RecordStore {
    /// Use the provided directory. Observation leaves an absent directory absent.
    pub fn new(directory: impl AsRef<Path>) -> Self {
        Self {
            directory: directory.as_ref().to_owned(),
            prior_schema: None,
        }
    }

    /// Also accept an existing engine record schema in the same JSON envelope.
    ///
    /// Adopting an already-active stack leaves its record bytes untouched.
    /// Callers with records in another store can implement [`EnvironmentState`].
    pub fn with_prior_schema(mut self, schema: &str) -> Self {
        self.prior_schema = Some(schema.to_owned());
        self
    }

    /// Directory containing records and locks.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Filename used for this project's record.
    pub fn record_path(&self, scope: &Scope) -> io::Result<PathBuf> {
        scope.validate()?;
        Ok(self.directory.join(Paths::new(scope).record))
    }

    fn decode(&self, bytes: &[u8]) -> io::Result<EnvironmentRecord> {
        let record: EnvironmentRecord = serde_json::from_slice(bytes)?;
        if record.engine.schema != SCHEMA
            && Some(record.engine.schema.as_str()) != self.prior_schema.as_deref()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown environment record schema",
            ));
        }
        Ok(record)
    }
}

impl EnvironmentState for RecordStore {
    fn read(&self, scope: &Scope) -> io::Result<Option<EnvironmentRecord>> {
        record_file::read(&self.record_path(scope)?, MAX_RECORD_BYTES)?
            .map(|bytes| self.decode(&bytes))
            .transpose()
    }

    fn busy(&self, scope: &Scope) -> io::Result<bool> {
        scope.validate()?;
        let Some(dir) = Directory::open_optional(&self.directory)? else {
            return Ok(false);
        };
        let paths = Paths::new(scope);
        if record_file::environment_record_has_lease(&self.directory, scope.project())? {
            return Ok(true);
        }
        let Some(gate) =
            record_file::optional(dir.open_file(OsStr::new(&paths.gate), OFlags::RDWR))?
        else {
            // Holds are only created after admission exists.
            return Ok(false);
        };
        if !try_exclusive(&dir, &paths.gate, &gate)? {
            return Ok(true);
        }
        // Hold admission across the probe. A status read must not contend on
        // the hold file while an attach or the last release uses it.
        let _gate = FileLock(gate);
        busy(&dir, &paths.holds)
    }

    fn try_lock(&self, scope: &Scope) -> io::Result<Option<Box<dyn StateGuard<'_> + '_>>> {
        scope.validate()?;
        let paths = Paths::new(scope);
        record_file::ensure_directory(&self.directory)?;
        let dir = Directory::open(&self.directory)?;
        let gate = dir.open_file(OsStr::new(&paths.gate), OFlags::RDWR | OFlags::CREATE)?;
        if !try_exclusive(&dir, &paths.gate, &gate)? {
            return Ok(None);
        }
        if record_file::environment_record_has_lease(&self.directory, scope.project())? {
            return Ok(None);
        }
        Ok(Some(Box::new(FileAdmission {
            dir,
            paths,
            store: self,
            _gate: FileLock(gate),
        })))
    }
}

#[derive(Debug)]
struct Paths {
    project: String,
    record: String,
    gate: String,
    holds: String,
}

impl Paths {
    fn new(scope: &Scope) -> Self {
        let project = scope.project();
        Self {
            project: project.to_owned(),
            record: format!("{project}.json"),
            gate: format!("{project}.lock"),
            holds: format!("{project}.holds.lock"),
        }
    }
}

#[derive(Debug)]
struct FileAdmission<'store> {
    dir: Directory,
    paths: Paths,
    store: &'store RecordStore,
    _gate: FileLock,
}

impl<'store> StateGuard<'store> for FileAdmission<'store> {
    fn read(&self) -> io::Result<Option<EnvironmentRecord>> {
        self.dir
            .read(OsStr::new(&self.paths.record), MAX_RECORD_BYTES)?
            .map(|bytes| self.store.decode(&bytes))
            .transpose()
    }

    fn held(&self) -> io::Result<bool> {
        busy(&self.dir, &self.paths.holds)
    }

    fn write(&mut self, record: &EnvironmentRecord) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(record)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "environment record is too large",
            ));
        }
        self.store.decode(&bytes)?;
        if record_file::environment_record_has_lease(&self.store.directory, &self.paths.project)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "environment record path is occupied by a checkout lease record",
            ));
        }
        self.dir
            .publish(OsStr::new(&self.paths.record), &bytes, Publish::Replace)
    }

    fn hold(&mut self) -> io::Result<Box<dyn HoldGuard + 'store>> {
        let path = OsStr::new(&self.paths.holds);
        let file = self.dir.open_file(path, OFlags::RDWR | OFlags::CREATE)?;
        file.try_lock_shared().map_err(io::Error::from)?;
        self.dir.verify_lock_path(path, &file)?;
        Ok(Box::new(FileLock(file)))
    }
}

#[derive(Debug)]
struct FileLock(File);

impl HoldGuard for FileLock {}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Release explicitly even if a fork briefly inherited the descriptor.
        let _ = self.0.unlock();
    }
}

fn busy(dir: &Directory, name: &str) -> io::Result<bool> {
    let Some(file) = record_file::optional(dir.open_file(OsStr::new(name), OFlags::RDWR))? else {
        return Ok(false);
    };
    if try_exclusive(dir, name, &file)? {
        file.unlock()?;
        return Ok(false);
    }
    Ok(true)
}

fn try_exclusive(dir: &Directory, name: &str, file: &File) -> io::Result<bool> {
    dir.try_lock_file(OsStr::new(name), file)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn existing_checkout_lease_records_block_environment_admission() {
        let temp = tempfile::tempdir().unwrap();
        let store = RecordStore::new(temp.path());
        let scope = Scope::new("app", Path::new("/checkout"), None).unwrap();
        let record = temp.path().join("app.json");
        std::fs::write(&record, b"legacy-lease").unwrap();
        assert!(store.busy(&scope).unwrap());
        assert!(store.try_lock(&scope).unwrap().is_none());
        assert_eq!(std::fs::read(&record).unwrap(), b"legacy-lease");

        std::fs::remove_file(&record).unwrap();
        let sidecar_dir = temp.path().join(".barge-lease-records");
        std::fs::create_dir(&sidecar_dir).unwrap();
        let sidecar = sidecar_dir.join("app.json");
        std::fs::write(&sidecar, b"sidecar-lease").unwrap();
        assert!(store.busy(&scope).unwrap());
        assert!(store.try_lock(&scope).unwrap().is_none());
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"sidecar-lease");
    }

    #[test]
    fn environment_store_keeps_working_through_a_symlinked_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        std::fs::create_dir_all(target.join("records")).unwrap();
        let linked = temp.path().join("linked");
        symlink(&target, &linked).unwrap();
        let record_dir = linked.join("records");
        let store = RecordStore::new(&record_dir);
        let scope = Scope::new("app", Path::new("/checkout"), None).unwrap();

        let admission = store.try_lock(&scope).unwrap();
        assert!(admission.is_some());
        drop(admission);
        assert_eq!(store.read(&scope).unwrap(), None);
        assert!(target.join("records/app.lock").exists());
    }

    #[test]
    fn corrupt_environment_record_contents_keep_decode_errors() {
        let temp = tempfile::tempdir().unwrap();
        let store = RecordStore::new(temp.path());
        let scope = Scope::new("app", Path::new("/checkout"), None).unwrap();
        let path = store.record_path(&scope).unwrap();
        let admission = store.try_lock(&scope).unwrap().unwrap();

        for contents in [b"null".as_slice(), b"lease-old".as_slice()] {
            std::fs::write(&path, contents).unwrap();
            assert!(store.read(&scope).is_err());
            assert!(admission.read().is_err());
        }
    }
}
