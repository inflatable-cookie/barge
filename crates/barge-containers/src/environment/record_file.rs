//! Atomic owner-checked records in caller-controlled directories.
//!
//! Operations walk and pin each directory component without following
//! symlinks. Callers serialize compound updates with [`StoreAdmission`]. After
//! a sync error, read the record back to see whether the rename landed.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const STORE_ADMISSION_DIRECTORY: &str = ".barge-record-admission";
const STORE_ADMISSION_FILE: &str = "store.lock";

/// Create a record directory if needed and verify its owner and permissions.
///
/// Every component is opened with `O_NOFOLLOW` and is checked before any
/// missing child is created.
pub(crate) fn ensure_directory(path: &Path) -> io::Result<()> {
    Directory::open_or_create(path)?;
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

/// Exclusive admission for one record operation in a caller-owned store.
///
/// Every record in the directory shares a persistent lock file, matching the
/// environment store's exclusive admission model.
#[must_use = "hold admission until the record operation finishes"]
pub(crate) struct StoreAdmission {
    directory: Directory,
    _gate_directory: Directory,
    gate: File,
    name: OsString,
}

impl StoreAdmission {
    /// Acquire the store gate for a record whose parent directory exists.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let (parent, name) = split(path)?;
        let directory = Directory::open(parent)?;
        Self::lock(directory, name, LockWait::Blocking)?
            .ok_or_else(|| io::Error::other("blocking record admission unexpectedly returned busy"))
    }

    /// Acquire the store gate if the record's parent directory exists.
    pub(crate) fn open_optional(path: &Path) -> io::Result<Option<Self>> {
        let (parent, name) = split(path)?;
        let Some(directory) = Directory::open_optional(parent)? else {
            return Ok(None);
        };
        Self::lock(directory, name, LockWait::Blocking)
    }

    /// Read the record while holding store admission.
    pub(crate) fn read(&self, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
        self.directory.read(&self.name, max_bytes)
    }

    /// Publish the record while holding store admission.
    pub(crate) fn publish(&self, bytes: &[u8]) -> io::Result<()> {
        self.directory.publish(&self.name, bytes, Publish::Replace)
    }

    /// Remove the record while holding store admission. Absence is success.
    pub(crate) fn remove(&self) -> io::Result<()> {
        self.directory.remove(&self.name)
    }

    fn lock(directory: Directory, name: &OsStr, wait: LockWait) -> io::Result<Option<Self>> {
        let gate_directory =
            directory.open_or_create_child(OsStr::new(STORE_ADMISSION_DIRECTORY))?;
        let gate_name = OsStr::new(STORE_ADMISSION_FILE);
        let gate = gate_directory.open_file(gate_name, OFlags::RDWR | OFlags::CREATE)?;
        match wait {
            LockWait::Blocking => gate.lock()?,
            #[cfg(test)]
            LockWait::Try => match gate.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            },
        }
        directory.verify_directory_path(OsStr::new(STORE_ADMISSION_DIRECTORY), &gate_directory)?;
        gate_directory.verify_lock_path(gate_name, &gate)?;
        Ok(Some(Self {
            directory,
            _gate_directory: gate_directory,
            gate,
            name: name.to_owned(),
        }))
    }

    #[cfg(test)]
    fn try_open(path: &Path) -> io::Result<Option<Self>> {
        let (parent, name) = split(path)?;
        let directory = Directory::open(parent)?;
        Self::lock(directory, name, LockWait::Try)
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
        Self::walk(path, false)
    }

    fn open_or_create(path: &Path) -> io::Result<Self> {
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

    fn open_or_create_child(&self, name: &OsStr) -> io::Result<Self> {
        match fs::mkdirat(&self.0, name, Mode::from_raw_mode(0o700)) {
            Ok(()) => self.0.sync_all()?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let child = fs::openat(
            &self.0,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        check_owned_directory(&fs::fstat(&child)?)?;
        Ok(Self(child.into()))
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

    fn verify_directory_path(&self, name: &OsStr, directory: &Directory) -> io::Result<()> {
        let current = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let opened = fs::fstat(&directory.0)?;
        if current.st_dev != opened.st_dev
            || current.st_ino != opened.st_ino
            || FileType::from_raw_mode(current.st_mode) != FileType::Directory
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "record admission directory changed",
            ));
        }
        check_owned_directory(&opened)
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
    fn admission_gate_excludes_another_operation_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("record");
        let first = StoreAdmission::open(&record).unwrap();

        assert!(StoreAdmission::try_open(&record).unwrap().is_none());
        drop(first);

        assert!(StoreAdmission::try_open(&record).unwrap().is_some());
    }

    #[test]
    fn directory_creation_and_record_access_refuse_symlinked_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let linked = dir.path().join("linked");
        symlink(&target, &linked).unwrap();
        let record_dir = linked.join("records");
        let record = record_dir.join("record");

        assert!(ensure_directory(&record_dir).is_err());
        assert!(!target.join("records").exists());
        assert!(publish(&record, b"bytes").is_err());
        assert!(read(&record, 20).is_err());
        assert!(remove(&record).is_err());
    }
}
