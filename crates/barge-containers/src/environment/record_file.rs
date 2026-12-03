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
    reject_project_gate_name(name)?;
    let Some(dir) = Directory::open_optional_strict(parent)? else {
        return Ok(None);
    };
    dir.read(name, max_bytes)
}

/// Remove a lease record under the environment store's project gate.
///
/// An absent parent or record is a no-op and does not create a gate file.
pub(crate) fn remove_under_admission(path: &Path, gate_name: &OsStr) -> io::Result<()> {
    let (parent, record_name) = split(path)?;
    reject_project_gate_name(record_name)?;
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
        reject_project_gate_name(name)?;
        let directory = Directory::open_strict(parent)?;
        Self::lock(directory, name, gate_name, LockWait::Blocking)?
            .ok_or_else(|| io::Error::other("blocking record admission unexpectedly returned busy"))
    }

    /// Publish the record while holding store admission.
    pub(crate) fn publish(&self, bytes: &[u8]) -> io::Result<()> {
        self.directory.publish(&self.name, bytes, Publish::Replace)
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
        reject_project_gate_name(name)?;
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

/// Whether a filename can alias an environment project's persistent gate.
///
/// The environment store uses `<project>.lock`; reserve that filename shape
/// even when this lease lives under a different profile/project pair. Match
/// the ASCII suffix without regard to case for default case-insensitive APFS.
pub(crate) fn is_project_gate_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some((project, suffix)) = name.rsplit_once('.') else {
        return false;
    };
    suffix.eq_ignore_ascii_case("lock")
        && !project.is_empty()
        && project.len() <= 200
        && project
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && project
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn reject_project_gate_name(name: &OsStr) -> io::Result<()> {
    if is_project_gate_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "lease record filename is reserved for an environment project gate",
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
