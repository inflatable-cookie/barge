//! Atomic owner-checked records in caller-controlled directories.
//!
//! Operations pin the immediate directory and never follow a record symlink.
//! The caller serializes compound updates and controls ancestor directories.
//! Lease records have stricter component walking and use the environment
//! store's project gate. After a sync error, read the record back to see
//! whether the rename landed.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const LEASE_SIDECAR_DIR: &str = ".barge-lease-records";
const LEASE_SIDECAR_ACTIVE: &[u8] = b"barge-lease-record/v1\nactive\n";
const LEASE_SIDECAR_CLEARED: &[u8] = b"barge-lease-record/v1\ncleared\n";
const CASE_SENSITIVITY_MARKER: &str = ".case-sensitivity";

/// State of a collision-safe lease record, including legacy flat-path values.
pub(crate) enum LeaseRecordState {
    /// Neither a sidecar nor a legacy record exists.
    Missing,
    /// A durable sidecar tombstone overrides any legacy flat-path value.
    Cleared,
    /// An active, atomically published sidecar value.
    Active(Vec<u8>),
    /// A prior flat-path value that has not yet been migrated.
    Legacy(Vec<u8>),
}

/// Create a record directory and verify its final component's owner and mode.
/// Ancestor directories remain under the caller's custody.
pub(crate) fn ensure_directory(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    Directory::open(path)?;
    Ok(())
}

/// Create a lease record directory after rejecting symlinked path components.
pub(crate) fn ensure_directory_strict(path: &Path) -> io::Result<()> {
    Directory::open_or_create_strict(path)?;
    Ok(())
}

/// Read an owned regular file, or return `None` if its path is absent.
///
/// Reads at most `max_bytes` and refuses oversized or group-writable records.
pub fn read(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let (parent, name) = split(path)?;
    let Some(dir) = Directory::open_optional(parent)? else {
        return Ok(None);
    };
    dir.read(name, max_bytes)
}

/// Publish complete bytes through a sibling temporary and an atomic rename.
///
/// Uses ordinary file creation permissions, clearing group and other write
/// bits. The parent directory must exist.
pub fn publish(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (parent, name) = split(path)?;
    Directory::open(parent)?.publish(name, bytes, Publish::Replace)
}

/// Publish complete bytes with mode `0600`, independent of the umask.
pub fn publish_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (parent, name) = split(path)?;
    Directory::open(parent)?.publish(name, bytes, Publish::Private)
}

/// Remove an owned regular file and sync the directory. Absence is success.
pub fn remove(path: &Path) -> io::Result<()> {
    let (parent, name) = split(path)?;
    if let Some(dir) = Directory::open_optional(parent)? {
        dir.remove(name)?;
    }
    Ok(())
}

/// Read a lease record without following any directory component symlink.
pub(crate) fn read_strict(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let (parent, name) = split(path)?;
    let Some(dir) = Directory::open_optional_strict(parent)? else {
        return Ok(None);
    };
    dir.read(name, max_bytes)
}

/// Classify a write path against the environment namespace on its filesystem.
///
/// Exact lowercase names always alias the store. Mixed-case candidates alias
/// only on a case-insensitive filesystem; a short, private probe distinguishes
/// case-sensitive APFS and Linux filesystems before choosing the gate.
pub(crate) fn environment_entry_for_write(path: &Path) -> io::Result<Option<EnvironmentEntry>> {
    let (parent, name) = split(path)?;
    let Some(entry) = environment_entry(name) else {
        return Ok(None);
    };
    if name == OsStr::new(&entry.file_name()) {
        return Ok(Some(entry));
    }
    let directory = Directory::open_strict(parent)?;
    if directory.same_entry(name, OsStr::new(&entry.file_name()))? == Some(true) {
        return Ok(Some(entry));
    }
    Ok((!directory.is_case_sensitive()?).then_some(entry))
}

/// Classify an existing path without creating anything.
pub(crate) fn environment_entry_for_existing(path: &Path) -> io::Result<Option<EnvironmentEntry>> {
    let (parent, name) = split(path)?;
    let Some(entry) = environment_entry(name) else {
        return Ok(None);
    };
    let canonical_name = entry.file_name();
    if name == OsStr::new(&canonical_name) {
        return Ok(Some(entry));
    }
    let Some(directory) = Directory::open_optional_strict(parent)? else {
        return Ok(None);
    };
    if directory.same_entry(name, OsStr::new(&canonical_name))? == Some(true) {
        return Ok(Some(entry));
    }
    let sidecar_dir_path = parent.join(LEASE_SIDECAR_DIR);
    if let Some(sidecar_dir) = Directory::open_optional_strict(&sidecar_dir_path)? {
        if let Some(marker) = sidecar_dir.read(OsStr::new(CASE_SENSITIVITY_MARKER), 32)? {
            if marker == b"case-insensitive" {
                return Ok(Some(entry));
            }
            if marker == b"case-sensitive" {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid lease sidecar case mode",
            ));
        }
    }
    Ok(None)
}

/// Read a sidecar override first, then a legacy flat-path value.
pub(crate) fn read_lease_record(
    path: &Path,
    entry: &EnvironmentEntry,
) -> io::Result<LeaseRecordState> {
    let legacy = read_strict(path, usize::MAX)?;
    match read_lease_override(path, entry)? {
        LeaseRecordState::Missing => match legacy {
            Some(bytes) => Ok(LeaseRecordState::Legacy(bytes)),
            None => Ok(LeaseRecordState::Missing),
        },
        state => Ok(state),
    }
}

/// Atomically publish a lease value or tombstone in the private sidecar.
pub(crate) fn publish_lease_record(
    path: &Path,
    entry: &EnvironmentEntry,
    id: Option<&[u8]>,
) -> io::Result<()> {
    let (parent, _) = split(path)?;
    let sidecar_dir_path = parent.join(LEASE_SIDECAR_DIR);
    Directory::open_or_create_strict(&sidecar_dir_path)?;
    let directory = Directory::open_strict(&sidecar_dir_path)?;
    let case_sensitive = directory.is_case_sensitive()?;
    match directory.read(OsStr::new(CASE_SENSITIVITY_MARKER), 32)? {
        Some(marker) if marker.as_slice() == marker_bytes(case_sensitive) => {}
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "lease sidecar filesystem case mode changed",
            ));
        }
        None => directory.publish(
            OsStr::new(CASE_SENSITIVITY_MARKER),
            marker_bytes(case_sensitive),
            Publish::Private,
        )?,
    }
    let bytes = match id {
        Some(id) => {
            let mut bytes = LEASE_SIDECAR_ACTIVE.to_vec();
            bytes.extend_from_slice(id);
            bytes
        }
        None => LEASE_SIDECAR_CLEARED.to_vec(),
    };
    directory.publish(OsStr::new(&entry.file_name()), &bytes, Publish::Private)
}

/// Whether a lease sidecar or a legacy lease value occupies an environment
/// record slot. The caller uses this only for admission; record reads still
/// decode the record path and preserve corruption errors.
pub(crate) fn environment_record_has_lease(record_dir: &Path, project: &str) -> io::Result<bool> {
    let entry = EnvironmentEntry::Record(project.to_owned());
    let sidecar_dir_path = record_dir.join(LEASE_SIDECAR_DIR);
    if let Some(directory) = Directory::open_optional(&sidecar_dir_path)? {
        if let Some(bytes) = directory.read(OsStr::new(&entry.file_name()), usize::MAX)? {
            return match decode_lease_override(&bytes)? {
                LeaseRecordState::Active(_) => Ok(true),
                LeaseRecordState::Cleared => Ok(read(
                    &record_dir.join(format!("{project}.json")),
                    usize::MAX,
                )?
                .as_deref()
                .is_some_and(is_lease_id_record)),
                LeaseRecordState::Missing | LeaseRecordState::Legacy(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid lease sidecar state",
                )),
            };
        }
    }
    Ok(
        read(&record_dir.join(format!("{project}.json")), usize::MAX)?
            .as_deref()
            .is_some_and(is_lease_id_record),
    )
}

fn read_lease_override(path: &Path, entry: &EnvironmentEntry) -> io::Result<LeaseRecordState> {
    let (parent, name) = split(path)?;
    let sidecar_dir_path = parent.join(LEASE_SIDECAR_DIR);
    let Some(directory) = Directory::open_optional_strict(&sidecar_dir_path)? else {
        return Ok(LeaseRecordState::Missing);
    };
    let canonical_name = entry.file_name();
    if name != OsStr::new(&canonical_name) {
        match directory.read(OsStr::new(CASE_SENSITIVITY_MARKER), 32)? {
            Some(marker) if marker == b"case-insensitive" => {}
            Some(marker) if marker == b"case-sensitive" => return Ok(LeaseRecordState::Missing),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid lease sidecar case mode",
                ));
            }
            None => return Ok(LeaseRecordState::Missing),
        }
    }
    let Some(bytes) = directory.read(OsStr::new(&canonical_name), usize::MAX)? else {
        return Ok(LeaseRecordState::Missing);
    };
    decode_lease_override(&bytes)
}

fn decode_lease_override(bytes: &[u8]) -> io::Result<LeaseRecordState> {
    if bytes == LEASE_SIDECAR_CLEARED {
        return Ok(LeaseRecordState::Cleared);
    }
    let Some(id) = bytes.strip_prefix(LEASE_SIDECAR_ACTIVE) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid lease sidecar record",
        ));
    };
    if !is_lease_id_record(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid lease ID in sidecar record",
        ));
    }
    Ok(LeaseRecordState::Active(id.to_vec()))
}

fn marker_bytes(case_sensitive: bool) -> &'static [u8] {
    if case_sensitive {
        b"case-sensitive"
    } else {
        b"case-insensitive"
    }
}

/// Remove a lease record under the environment store's project gate.
///
/// An absent parent or record is a no-op and does not create a gate file.
pub(crate) fn remove_under_admission(path: &Path, gate_name: &OsStr) -> io::Result<()> {
    let (parent, record_name) = split(path)?;
    let Some(directory) = Directory::open_optional_strict(parent)? else {
        return Ok(());
    };

    if let Some(gate) = optional(directory.open_file(gate_name, OFlags::RDWR))? {
        directory.lock_file(gate_name, &gate)?;
        return directory.remove(record_name);
    }

    if !directory.contains_record(record_name)? {
        return Ok(());
    }

    let gate = directory.open_file(gate_name, OFlags::RDWR | OFlags::CREATE)?;
    directory.lock_file(gate_name, &gate)?;
    directory.remove(record_name)
}

/// Clear a lease record that aliases an environment store entry.
///
/// The sidecar tombstone is published atomically; gate and hold-lock inodes are
/// never replaced or truncated. A legacy JSON-path lease is removed only after
/// the tombstone is durable.
pub(crate) fn remove_lease_under_admission(
    path: &Path,
    entry: &EnvironmentEntry,
) -> io::Result<()> {
    let state = read_lease_record(path, entry)?;
    let legacy_record = matches!(entry, EnvironmentEntry::Record(_))
        && read_strict(path, usize::MAX)?
            .as_deref()
            .is_some_and(is_lease_id_record);
    if !lease_record_is_active(&state) && !legacy_record {
        return Ok(());
    }

    let gate_name = format!("{}.lock", entry.project());
    let admission = StoreAdmission::open_strict(path, OsStr::new(&gate_name))?;
    if matches!(entry, EnvironmentEntry::Holds(_)) {
        admission.ensure_entry_unlocked()?;
    }
    let state = read_lease_record(path, entry)?;
    let legacy_record = matches!(entry, EnvironmentEntry::Record(_))
        && read_strict(path, usize::MAX)?
            .as_deref()
            .is_some_and(is_lease_id_record);
    if !lease_record_is_active(&state) && !legacy_record {
        return Ok(());
    }

    publish_lease_record(path, entry, None)?;
    if legacy_record {
        admission.remove()?;
    }
    Ok(())
}

fn lease_record_is_active(state: &LeaseRecordState) -> bool {
    match state {
        LeaseRecordState::Active(bytes) | LeaseRecordState::Legacy(bytes) => {
            is_lease_id_record(bytes)
        }
        LeaseRecordState::Missing | LeaseRecordState::Cleared => false,
    }
}

/// Exclusive admission for a lease record under the environment store's
/// existing per-project lock file.
#[must_use = "hold admission until the record operation finishes"]
pub(crate) struct StoreAdmission {
    directory: Directory,
    gate: File,
    name: OsString,
}

impl StoreAdmission {
    /// Acquire the environment store's gate for a strict-path lease record.
    pub(crate) fn open_strict(path: &Path, gate_name: &OsStr) -> io::Result<Self> {
        let (parent, name) = split(path)?;
        let directory = Directory::open_strict(parent)?;
        Self::lock(directory, name, gate_name, LockWait::Blocking)?
            .ok_or_else(|| io::Error::other("blocking record admission unexpectedly returned busy"))
    }

    /// Publish the record while holding store admission.
    pub(crate) fn publish(&self, bytes: &[u8]) -> io::Result<()> {
        self.directory.publish(&self.name, bytes, Publish::Replace)
    }

    /// Ensure a colliding hold-lock path is not held by a live environment hold.
    pub(crate) fn ensure_entry_unlocked(&self) -> io::Result<()> {
        let Some(file) = optional(self.directory.open_file(&self.name, OFlags::RDWR))? else {
            return Ok(());
        };
        if !self.directory.try_lock_file(&self.name, &file)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "store entry is held by another operation",
            ));
        }
        file.unlock()
    }

    /// Remove an admitted non-lock entry and sync its directory.
    pub(crate) fn remove(&self) -> io::Result<()> {
        self.directory.remove(&self.name)
    }

    fn lock(
        directory: Directory,
        name: &OsStr,
        gate_name: &OsStr,
        wait: LockWait,
    ) -> io::Result<Option<Self>> {
        let gate = directory.open_file(gate_name, OFlags::RDWR | OFlags::CREATE)?;
        match wait {
            LockWait::Blocking => directory.lock_file(gate_name, &gate)?,
            #[cfg(test)]
            LockWait::Try => {
                if !directory.try_lock_file(gate_name, &gate)? {
                    return Ok(None);
                }
            }
        }
        Ok(Some(Self {
            directory,
            gate,
            name: name.to_owned(),
        }))
    }

    #[cfg(test)]
    pub(crate) fn try_open_strict(path: &Path, gate_name: &OsStr) -> io::Result<Option<Self>> {
        let (parent, name) = split(path)?;
        let directory = Directory::open_strict(parent)?;
        Self::lock(directory, name, gate_name, LockWait::Try)
    }
}

impl Drop for StoreAdmission {
    fn drop(&mut self) {
        // A fork can temporarily inherit the descriptor until exec.
        let _ = self.gate.unlock();
    }
}

enum LockWait {
    Blocking,
    #[cfg(test)]
    Try,
}

pub(super) fn split(path: &Path) -> io::Result<(&Path, &OsStr)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "record path has no filename")
    })?;
    Ok((parent, name))
}

#[derive(Debug)]
pub(super) struct Directory(File);

pub(super) enum Publish {
    Replace,
    Private,
    IfAbsent,
}

impl Directory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let dir = fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let stat = fs::fstat(&dir)?;
        check_owned_directory(&stat)?;
        Ok(Self(dir.into()))
    }

    fn open_strict(path: &Path) -> io::Result<Self> {
        Self::walk(path, false)
    }

    fn open_or_create_strict(path: &Path) -> io::Result<Self> {
        Self::walk(path, true)
    }

    fn walk(path: &Path, create: bool) -> io::Result<Self> {
        let path = absolute_path(path)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut directory: File = fs::open("/", flags, Mode::empty())?.into();
        for component in path.components() {
            let name = match component {
                Component::RootDir | Component::CurDir => continue,
                Component::ParentDir => {
                    directory = fs::openat(&directory, "..", flags, Mode::empty())?.into();
                    continue;
                }
                Component::Normal(name) => name,
                Component::Prefix(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "record path has an unsupported prefix",
                    ));
                }
            };
            let next = match fs::openat(&directory, name, flags, Mode::empty()) {
                Ok(next) => next,
                Err(Errno::NOENT) if create => {
                    match fs::mkdirat(&directory, name, Mode::from_raw_mode(0o755)) {
                        Ok(()) => directory.sync_all()?,
                        Err(Errno::EXIST) => {}
                        Err(error) => return Err(error.into()),
                    }
                    fs::openat(&directory, name, flags, Mode::empty())?
                }
                Err(error) => return Err(error.into()),
            };
            directory = next.into();
        }
        check_owned_directory(&fs::fstat(&directory)?)?;
        Ok(Self(directory))
    }

    pub(super) fn open_optional(path: &Path) -> io::Result<Option<Self>> {
        optional(Self::open(path))
    }

    fn open_optional_strict(path: &Path) -> io::Result<Option<Self>> {
        optional(Self::open_strict(path))
    }

    pub(super) fn lock_file(&self, name: &OsStr, file: &File) -> io::Result<()> {
        file.lock()?;
        if let Err(error) = self.verify_lock_path(name, file) {
            let _ = file.unlock();
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn try_lock_file(&self, name: &OsStr, file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => {
                if let Err(error) = self.verify_lock_path(name, file) {
                    let _ = file.unlock();
                    return Err(error);
                }
                Ok(true)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub(super) fn read(&self, name: &OsStr, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = optional(self.open_file(name, OFlags::RDONLY))? else {
            return Ok(None);
        };
        check_private_write(&fs::fstat(&file)?)?;
        let mut bytes = Vec::new();
        file.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record is too large",
            ));
        }
        Ok(Some(bytes))
    }

    pub(super) fn publish(&self, name: &OsStr, bytes: &[u8], mode: Publish) -> io::Result<()> {
        if !matches!(mode, Publish::IfAbsent) {
            optional(self.check_entry(name, matches!(mode, Publish::Private)))?;
        }
        let (temp, mut file) = self.stage(&mode)?;
        let result = (|| {
            let permissions = match mode {
                Publish::Private | Publish::IfAbsent => 0o600,
                Publish::Replace => fs::fstat(&file)?.st_mode & 0o755,
            };
            fs::fchmod(&file, Mode::from_raw_mode(permissions))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            match mode {
                Publish::IfAbsent => {
                    fs::linkat(&self.0, &temp, &self.0, name, AtFlags::empty())?;
                    fs::unlinkat(&self.0, &temp, AtFlags::empty())?;
                }
                Publish::Private | Publish::Replace => {
                    optional(self.check_entry(name, matches!(mode, Publish::Private)))?;
                    fs::renameat(&self.0, &temp, &self.0, name)?;
                }
            }
            self.0.sync_all()
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&self.0, &temp, AtFlags::empty());
        }
        result
    }

    fn stage(&self, publish: &Publish) -> io::Result<(String, File)> {
        let mode = match publish {
            Publish::Replace => 0o666,
            Publish::Private | Publish::IfAbsent => 0o600,
        };
        loop {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp = format!(".barge-record-{}-{counter}.tmp", std::process::id());
            match fs::openat(
                &self.0,
                &temp,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::from_raw_mode(mode),
            ) {
                Ok(file) => return Ok((temp, file.into())),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(super) fn remove(&self, name: &OsStr) -> io::Result<()> {
        if optional(self.check_entry(name, false))?.is_some()
            && optional(fs::unlinkat(&self.0, name, AtFlags::empty()).map_err(io::Error::from))?
                .is_some()
        {
            self.0.sync_all()?;
        }
        Ok(())
    }

    fn same_entry(&self, left: &OsStr, right: &OsStr) -> io::Result<Option<bool>> {
        let left = match fs::statat(&self.0, left, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let right = match fs::statat(&self.0, right, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(Some(false)),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(
            left.st_dev == right.st_dev && left.st_ino == right.st_ino,
        ))
    }

    fn is_case_sensitive(&self) -> io::Result<bool> {
        loop {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let lower = format!(".barge-case-{}-{counter}-a", std::process::id());
            let upper = format!(".barge-case-{}-{counter}-A", std::process::id());
            let file = match fs::openat(
                &self.0,
                lower.as_str(),
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            ) {
                Ok(file) => File::from(file),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            };
            check_owned_file(&fs::fstat(&file)?)?;
            let sensitive = match fs::statat(&self.0, upper.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => false,
                Err(Errno::NOENT) => true,
                Err(error) => {
                    let _ = fs::unlinkat(&self.0, lower.as_str(), AtFlags::empty());
                    return Err(error.into());
                }
            };
            drop(file);
            fs::unlinkat(&self.0, lower.as_str(), AtFlags::empty())?;
            self.0.sync_all()?;
            return Ok(sensitive);
        }
    }

    pub(super) fn open_file(&self, name: &OsStr, flags: OFlags) -> io::Result<File> {
        let fd = fs::openat(
            &self.0,
            name,
            flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::RUSR | Mode::WUSR,
        )?;
        check_owned_file(&fs::fstat(&fd)?)?;
        Ok(fd.into())
    }

    pub(super) fn verify_lock_path(&self, name: &OsStr, file: &File) -> io::Result<()> {
        let current = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let opened = fs::fstat(file)?;
        if current.st_dev != opened.st_dev
            || current.st_ino != opened.st_ino
            || opened.st_nlink != 1
            || opened.st_mode & 0o022 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "lock path or permissions changed",
            ));
        }
        Ok(())
    }

    fn contains_record(&self, name: &OsStr) -> io::Result<bool> {
        match fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                check_owned_file(&stat)?;
                check_private_write(&stat)?;
                Ok(true)
            }
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn check_entry(&self, name: &OsStr, private_write: bool) -> io::Result<()> {
        let stat = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        check_owned_file(&stat)?;
        if private_write {
            check_private_write(&stat)?;
        }
        Ok(())
    }
}

fn check_owned_directory(stat: &fs::Stat) -> io::Result<()> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || stat.st_mode & 0o022 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "record directory must be owned and writable only by the operator",
        ));
    }
    Ok(())
}

/// Which environment store entry a lease filename can alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EnvironmentEntry {
    /// The project's exclusive transition gate.
    Gate(String),
    /// The project's persisted environment record.
    Record(String),
    /// The project's shared hold lock.
    Holds(String),
}

impl EnvironmentEntry {
    /// Canonical filename used for the environment namespace entry.
    pub(crate) fn file_name(&self) -> String {
        match self {
            Self::Gate(project) => format!("{project}.lock"),
            Self::Record(project) => format!("{project}.json"),
            Self::Holds(project) => format!("{project}.holds.lock"),
        }
    }

    /// Project whose shared admission protects this entry.
    pub(crate) fn project(&self) -> &str {
        match self {
            Self::Gate(project) | Self::Record(project) | Self::Holds(project) => project,
        }
    }
}

/// Classify names in the environment store's flat filename namespace.
///
/// Suffix matching is case insensitive for default case-insensitive APFS. The
/// returned project is canonical lowercase because environment scopes require
/// lowercase project names.
pub(crate) fn environment_entry(name: &OsStr) -> Option<EnvironmentEntry> {
    let name = name.to_str()?;
    let (project, entry) = if let Some(project) = strip_suffix(name, ".holds.lock") {
        (project, 2)
    } else if let Some(project) = strip_suffix(name, ".lock") {
        (project, 0)
    } else {
        let project = strip_suffix(name, ".json")?;
        (project, 1)
    };
    if !valid_environment_project(project) {
        return None;
    }
    let project = project.to_ascii_lowercase();
    Some(match entry {
        0 => EnvironmentEntry::Gate(project),
        1 => EnvironmentEntry::Record(project),
        _ => EnvironmentEntry::Holds(project),
    })
}

fn strip_suffix<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let suffix_start = name.len().checked_sub(suffix.len())?;
    let project = name.get(..suffix_start)?;
    let actual_suffix = name.get(suffix_start..)?;
    actual_suffix
        .eq_ignore_ascii_case(suffix)
        .then_some(project)
}

fn valid_environment_project(project: &str) -> bool {
    !project.is_empty()
        && project.len() <= 200
        && project
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

/// Whether bytes encode a lease ID, after the same trimming used by lease APIs.
pub(crate) fn is_lease_id_record(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| {
        let id = text.trim();
        !id.is_empty()
            && id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    })
}

fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    #[cfg(target_os = "macos")]
    {
        normalize_macos_system_alias(path)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(path)
    }
}

#[cfg(target_os = "macos")]
fn normalize_macos_system_alias(path: PathBuf) -> io::Result<PathBuf> {
    let Some(Component::Normal(first)) = path.components().nth(1) else {
        return Ok(path);
    };
    let Some(alias) = first.to_str() else {
        return Ok(path);
    };
    if !["dev", "etc", "tmp", "var"].contains(&alias) {
        return Ok(path);
    }
    let alias_path = Path::new("/").join(alias);
    if !std::fs::symlink_metadata(&alias_path)?
        .file_type()
        .is_symlink()
    {
        return Ok(path);
    }
    let target = Path::new("/private").join(alias);
    if std::fs::canonicalize(&alias_path)? != target {
        return Ok(path);
    }
    let mut resolved = target;
    for component in path.components().skip(2) {
        match component {
            Component::Normal(name) => resolved.push(name),
            Component::ParentDir => resolved.push(".."),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Ok(resolved)
}

fn check_owned_file(stat: &fs::Stat) -> io::Result<()> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "record must be an owned regular file",
        ));
    }
    Ok(())
}

fn check_private_write(stat: &fs::Stat) -> io::Result<()> {
    if stat.st_mode & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "record must be writable only by the operator",
        ));
    }
    Ok(())
}

pub(super) fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::process::Command;

    use super::*;

    #[test]
    fn publish_honors_umask_and_replaces_legacy_permissions() {
        const FIXTURE: &str = "BARGE_RECORD_FILE_MODE_FIXTURE";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let dir = Path::new(&path);
            publish(&dir.join("normal"), b"new bytes").unwrap();
            publish_private(&dir.join("private"), b"secret").unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mode = |name: &str| {
            dir.path()
                .join(name)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        for (mask, expected) in [("077", 0o600), ("022", 0o644), ("002", 0o644)] {
            let legacy = dir.path().join("normal");
            std::fs::write(&legacy, b"legacy").unwrap();
            std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o664)).unwrap();
            // Change umask in an isolated test process.
            let result = Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"umask "$1" && exec "$2" --exact environment::record_file::tests::publish_honors_umask_and_replaces_legacy_permissions"#)
                .arg("record-file")
                .arg(mask)
                .arg(std::env::current_exe().unwrap())
                .env(FIXTURE, dir.path())
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            assert_eq!(mode("normal"), expected);
            assert_eq!(mode("private"), 0o600);
            assert_eq!(read(&legacy, 20).unwrap().unwrap(), b"new bytes");
        }

        let legacy = dir.path().join("legacy-removal");
        std::fs::write(&legacy, b"legacy").unwrap();
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o664)).unwrap();
        remove(&legacy).unwrap();
        remove(&legacy).unwrap();
        assert_eq!(read(&legacy, 20).unwrap(), None);
    }

    #[test]
    fn symlink_and_non_regular_paths_are_refused_and_the_read_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        let link = dir.path().join("record");
        publish(&victim, b"original").unwrap();
        symlink(&victim, &link).unwrap();
        assert!(publish(&link, b"replacement").is_err());
        assert!(remove(&link).is_err());
        assert!(read(&link, 20).is_err());
        assert!(read(&victim, 3).is_err());
        assert_eq!(read(&victim, 8).unwrap().unwrap(), b"original");
        assert!(remove(dir.path()).is_err());
        let linked_dir = dir.path().join("linked-dir");
        symlink(dir.path(), &linked_dir).unwrap();
        assert!(read(&linked_dir.join("victim"), 20).is_err());
        remove(&dir.path().join("missing/record")).unwrap();
    }

    #[test]
    fn readers_never_see_partial_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let old = vec![b'a'; 16 * 1024];
        let new = vec![b'b'; 16 * 1024];
        publish(&record, &old).unwrap();

        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|thread| {
            thread.spawn(|| {
                barrier.wait();
                for _ in 0..16 {
                    publish(&record, &new).unwrap();
                    publish(&record, &old).unwrap();
                }
            });
            barrier.wait();
            for _ in 0..64 {
                let observed = read(&record, old.len()).unwrap().unwrap();
                assert!(observed == old || observed == new);
            }
        });
        assert_eq!(read(&record, old.len()).unwrap().unwrap(), old);
    }

    #[test]
    fn directory_creation_and_record_access_refuse_symlinked_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let target_records = target.join("records");
        std::fs::create_dir(&target_records).unwrap();
        let linked = dir.path().join("linked");
        symlink(&target, &linked).unwrap();
        let record_dir = linked.join("records");
        let record = record_dir.join("record");

        assert!(ensure_directory_strict(&record_dir).is_err());
        assert!(StoreAdmission::open_strict(&record, OsStr::new("app.lock")).is_err());
        assert!(read_strict(&record, 20).is_err());
        assert!(remove_under_admission(&record, OsStr::new("app.lock")).is_err());
        assert!(!target_records.join("app.lock").exists());
    }

    #[test]
    fn existing_record_helpers_keep_following_ancestor_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let target_records = target.join("records");
        std::fs::create_dir_all(&target_records).unwrap();
        let linked = dir.path().join("linked");
        symlink(&target, &linked).unwrap();
        let record = linked.join("records/record");

        publish(&record, b"bytes").unwrap();
        assert_eq!(read(&record, 20).unwrap().unwrap(), b"bytes");
        remove(&record).unwrap();
    }
}
