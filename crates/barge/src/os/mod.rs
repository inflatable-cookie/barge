//! The platform seam: every syscall and errno in the crate lives here — volume
//! identity at a mount, free space, and the descriptor-relative helpers every
//! other module calls: opening a folder or a lock without following a symlink,
//! advisory locks, an inheritable descriptor and a no-replace rename.
//!
//! A path convention that is not a syscall stays with the fact it belongs to: the
//! random source with root-ID minting, and the account state folder and home
//! folder with the state module. Markers are portable, so a new platform is a new
//! identity, free-space and lock-call implementation here, not a redesign.

#[cfg(not(unix))]
compile_error!("Barge supports unix platforms; macOS is first and Linux follows.");

pub mod fake;

#[cfg(any(test, target_os = "linux"))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
/// Walks that never follow a symlink: `openat`, `fstatat`, `unlinkat`.
pub(crate) mod tree;

use std::fmt;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::hold::Mode;

pub use fake::FakeOs;
pub use tree::TreeSize;
pub(crate) use tree::{
    inspect_straggler, measure_tree, Reaped, Removed, StragglerWalkOutcome, Tree,
};

/// Coarse memory pressure level reported by the host OS (macOS
/// `kern.memorystatus_vm_pressure_level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressure {
    /// Normal memory pressure.
    Normal,
    /// Elevated memory pressure (`WARN`).
    Warn,
    /// Critical memory pressure (`CRITICAL`).
    Critical,
}

impl MemoryPressure {
    /// Stable lowercase name for diagnostics and explanations.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }
}

/// Live host memory, pressure and CPU load facts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostLoad {
    /// Available memory in bytes.
    pub mem_available_bytes: Option<u64>,
    /// Total physical memory in bytes.
    pub mem_total_bytes: Option<u64>,
    /// Linux PSI memory pressure (`some avg10` as a fraction, `0.0..=1.0`).
    pub mem_pressure: Option<f64>,
    /// macOS memory pressure level (`normal`, `warn` or `critical`).
    pub pressure_level: Option<MemoryPressure>,
    /// 1-minute load average divided by online CPU cores.
    pub load_per_core: Option<f64>,
}

impl HostLoad {
    /// True when the host OS reports critical memory pressure.
    pub fn is_critical(&self) -> bool {
        self.pressure_level == Some(MemoryPressure::Critical)
    }
}

/// Read live host memory, pressure and load facts from the operating system.
pub fn host_load() -> HostLoad {
    #[cfg(target_os = "macos")]
    {
        macos::host_load()
    }
    #[cfg(target_os = "linux")]
    {
        linux::host_load()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        HostLoad::default()
    }
}

/// Console session lock state; an unsupported platform is unknown.
pub fn console_lock_state() -> crate::run::LockState {
    #[cfg(target_os = "macos")]
    {
        macos::console_lock_state()
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::run::LockState::Unknown
    }
}

/// Best-effort low I/O priority guard that restores the prior policy on drop.
#[derive(Debug)]
pub(crate) struct IoPriorityGuard {
    #[cfg(target_os = "macos")]
    previous: Option<libc::c_int>,
    #[cfg(target_os = "linux")]
    previous: Option<libc::c_long>,
}

impl Drop for IoPriorityGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(previous) = self.previous {
            macos::restore_io_priority(previous);
        }
        #[cfg(target_os = "linux")]
        if let Some(previous) = self.previous {
            linux::restore_io_priority(previous);
        }
    }
}

/// Lower this process's disk I/O priority for background housekeeping.
pub(crate) fn low_io_priority() -> IoPriorityGuard {
    #[cfg(target_os = "macos")]
    {
        IoPriorityGuard {
            previous: macos::set_low_io_priority(),
        }
    }
    #[cfg(target_os = "linux")]
    {
        IoPriorityGuard {
            previous: linux::set_low_io_priority(),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        IoPriorityGuard {}
    }
}

/// Total physical memory, if the host can report it.
pub(crate) fn memory_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        macos::memory_bytes()
    }
    #[cfg(target_os = "linux")]
    {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        let total = info
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))?;
        let mut fields = total.split_whitespace();
        let kib = fields.next()?.parse::<u64>().ok()?;
        (fields.next()? == "kB").then_some(())?;
        kib.checked_mul(1024)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The filesystem and inode an open descriptor names.
pub(crate) fn file_identity(file: &File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// The filesystem and inode a path names right now, or `None` when it is gone.
pub(crate) fn path_identity(path: &Path) -> std::io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(source),
    }
}

/// The filesystem device of a path, following symlinks.
pub(crate) fn path_device(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).map(|metadata| metadata.dev())
}

pub(crate) fn directory_on_device(metadata: &std::fs::Metadata, device: u64) -> bool {
    use std::os::unix::fs::MetadataExt;

    metadata.is_dir() && metadata.dev() == device
}

/// Whether the test process runs as root, which ignores file modes. A test that
/// relies on a mode denying access has nothing to test there and skips.
#[cfg(test)]
pub(crate) fn running_as_root() -> bool {
    effective_uid() == 0
}

/// The effective user ID for filesystem ownership checks.
pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and returns the process's effective UID.
    #[allow(unsafe_code)]
    unsafe {
        libc::geteuid()
    }
}

/// The effective group ID for filesystem ownership checks.
#[cfg(target_os = "macos")]
pub(crate) fn effective_gid() -> u32 {
    // SAFETY: getegid has no preconditions and returns the process's effective GID.
    #[allow(unsafe_code)]
    unsafe {
        libc::getegid()
    }
}

/// Open a marker without following a symlink at either the root or marker.
pub(crate) fn open_marker(folder: &Path, name: &str) -> std::io::Result<File> {
    let directory = open_directory(folder)?;
    open_marker_at(&directory, name)
}

/// Open a folder without following a symlink at it.
pub(crate) fn open_directory(folder: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(folder)
}

/// Open a regular file without following a symlink at it.
pub(crate) fn open_regular_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(file)
}

/// Set a directory's mode through its already-open descriptor.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn set_directory_mode(directory: &File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    directory.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Open a file inside an open folder, without following a symlink at it.
pub(crate) fn open_marker_at(directory: &File, name: &str) -> std::io::Result<File> {
    open_file_at(directory, name, libc::O_RDONLY | libc::O_NONBLOCK)
}

/// Create a marker in an open directory, refusing an existing name.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn create_empty_file_at(directory: &File, name: &str) -> std::io::Result<()> {
    open_file_at(
        directory,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )
    .map(drop)
}

fn open_file_at(directory: &File, name: &str, flags: libc::c_int) -> std::io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};

    let name = CString::new(name).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: the directory descriptor and NUL-terminated name are valid;
    // a successful openat returns a new descriptor owned by File.
    #[allow(unsafe_code)]
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[allow(unsafe_code)]
    // SAFETY: openat returned a valid new descriptor, now owned by File.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// The platform facts Barge needs. Tests replace this with [`FakeOs`].
pub trait Os: fmt::Debug + Send + Sync {
    /// The volume UUID that owns `mount`, or `None` when it cannot be read.
    fn volume_identity(&self, mount: &Path) -> Result<Option<String>>;

    /// Free bytes available to the current user at `path`.
    fn free_bytes(&self, path: &Path) -> Result<u64>;

    /// Whether `mount` is the root of an operator-provisioned tmpfs or ramfs.
    fn is_ram_mount(&self, _mount: &Path) -> Result<bool> {
        Ok(false)
    }

    /// The mount point the platform assigns to a managed RAM disk label.
    fn managed_ram_mount(&self, label: &str) -> PathBuf {
        Path::new("/Volumes").join(label)
    }

    /// Create and mark a new managed RAM disk at the expected mount.
    fn create_ram_disk(&self, _mount: &Path, _size: u64, _id: &str) -> Result<()> {
        Err(Error::unsupported("managed RAM disks require macOS"))
    }

    /// Detach the verified RAM disk without forcing an unmount.
    fn eject_ram_disk(&self, _mount: &Path, _uuid: &str) -> Result<()> {
        Err(Error::unsupported("managed RAM disks require macOS"))
    }

    /// Whether the filesystem at `mount` enforces ownership (`None` when
    /// unknown or irrelevant). Managed RAM on macOS must enforce it.
    fn ram_owners_enforced(&self, _mount: &Path) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Live memory, pressure and CPU load of the host machine.
    fn host_load(&self) -> HostLoad {
        host_load()
    }
}

/// The platform implementation: filesystem identity and `statvfs` free space.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformOs;

/// The real platform seam.
pub fn platform() -> Arc<dyn Os> {
    Arc::new(PlatformOs)
}

impl Os for PlatformOs {
    fn volume_identity(&self, mount: &Path) -> Result<Option<String>> {
        if let Some(uuid) = test_identity(mount) {
            return Ok(Some(uuid));
        }
        #[cfg(target_os = "macos")]
        {
            macos::volume_uuid(mount)
        }
        #[cfg(target_os = "linux")]
        {
            linux::volume_uuid(mount)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = mount;
            unsupported_identity()
        }
    }

    fn free_bytes(&self, path: &Path) -> Result<u64> {
        free_space(path)
    }

    #[cfg(target_os = "linux")]
    fn is_ram_mount(&self, mount: &Path) -> Result<bool> {
        linux::is_ram_mount(mount)
    }

    #[cfg(target_os = "macos")]
    fn create_ram_disk(&self, mount: &Path, size: u64, id: &str) -> Result<()> {
        macos::ram::create(mount, size, id)
    }

    #[cfg(target_os = "macos")]
    fn eject_ram_disk(&self, mount: &Path, uuid: &str) -> Result<()> {
        macos::ram::eject(mount, uuid)
    }

    #[cfg(target_os = "macos")]
    fn ram_owners_enforced(&self, mount: &Path) -> Result<Option<bool>> {
        macos::volume_owners_enforced(mount)
    }

    #[cfg(target_os = "linux")]
    fn ram_owners_enforced(&self, mount: &Path) -> Result<Option<bool>> {
        // Tmpfs and ramfs enforce ownership already; there is no `noowners`.
        if self.is_ram_mount(mount)? {
            Ok(Some(true))
        } else {
            Ok(None)
        }
    }
}

#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
fn unsupported_identity() -> Result<Option<String>> {
    Err(Error::unsupported(
        "volume identity is not supported on this platform",
    ))
}

/// The environment variable that replaces the real volume identity.
///
/// This is Barge's only test affordance in the shipped binary: the CLI contract
/// tests register a fixture folder, so they set this to a fixed UUID instead of
/// depending on the host's own volume. Fixture folders are not real mount
/// points. Nothing in Barge sets it.
const TEST_IDENTITY_VAR: &str = "BARGE_TEST_VOLUME_UUID";

/// The fake identity, when the test hook is set and the path is a temporary one.
///
/// Only a path inside the process's own temporary directory is affected, so the
/// hook can never name a registered volume on a real drive. A value that is not
/// a canonical UUID is ignored rather than refused: this hook only stands in for
/// a fact the platform could not supply, and a real run never has it.
fn test_identity(mount: &Path) -> Option<String> {
    let value = std::env::var_os(TEST_IDENTITY_VAR)?;
    let value = value.to_str()?.trim();
    if value.is_empty() {
        return None;
    }
    let temporary = std::fs::canonicalize(std::env::temp_dir()).ok()?;
    let candidate = std::fs::canonicalize(mount).ok()?;
    if !candidate.starts_with(&temporary) {
        return None;
    }
    canonical_uuid(value).ok()
}

/// Normalise a volume UUID to the canonical uppercase 8-4-4-4-12 form.
///
/// A UUID that Barge cannot name exactly is refused: an identity Barge guessed
/// is not an identity.
pub fn canonical_uuid(text: &str) -> Result<String> {
    let trimmed = text.trim();
    let bytes = trimmed.as_bytes();
    let valid = bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    if !valid {
        return Err(Error::usage(format!(
            "volume UUID {trimmed:?} is not a 36-character 8-4-4-4-12 UUID"
        )));
    }
    Ok(trimmed.to_ascii_uppercase())
}

/// Normalise a stored volume identity, including a Linux btrfs subvolume ID.
pub(crate) fn canonical_identity(text: &str) -> Result<String> {
    let text = text.trim();
    if let Some((uuid, suffix)) = text.split_once(':') {
        let uuid = canonical_uuid(uuid)?;
        let id = suffix
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case("subvol="))
            .and_then(|_| suffix.get(7..))
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|id| *id > 0 && *id != 5)
            .ok_or_else(|| Error::usage(format!("invalid volume identity {text:?}")))?;
        Ok(format!("{uuid}:subvol={id}"))
    } else {
        canonical_uuid(text)
    }
}

#[cfg(unix)]
#[allow(unsafe_code)] // The two `statvfs` calls below carry their own SAFETY notes.
fn free_space(path: &Path) -> Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::usage(format!("path {} contains a NUL byte", path.display())))?;
    // SAFETY: `statvfs` writes one `libc::statvfs` into the buffer we own, and
    // the path is a valid NUL-terminated C string for the call's duration.
    let mut status: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call as described above.
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut status) };
    if result != 0 {
        return Err(Error::io(
            "cannot read free space at",
            path,
            &std::io::Error::last_os_error(),
        ));
    }
    let free = u128::from(status.f_bavail).saturating_mul(u128::from(status.f_frsize));
    Ok(u64::try_from(free).unwrap_or(u64::MAX))
}

/// Take an advisory lock on a file. `wait` blocks; otherwise the call reports
/// whether the lock was available.
pub(crate) fn flock(file: &File, mode: Mode, wait: bool) -> Result<bool> {
    let mut operation = match mode {
        Mode::Exclusive => libc::LOCK_EX,
        Mode::Shared => libc::LOCK_SH,
    };
    if !wait {
        operation |= libc::LOCK_NB;
    }
    loop {
        // SAFETY: flock takes an owned descriptor and integer flags.
        #[allow(unsafe_code)]
        let result = unsafe { libc::flock(file.as_raw_fd(), operation) };
        if result == 0 {
            return Ok(true);
        }
        let source = std::io::Error::last_os_error();
        if source.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if !wait && source.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(false);
        }
        return Err(Error::io(
            "cannot take a file lock on",
            Path::new("<descriptor>"),
            &source,
        ));
    }
}

pub(crate) fn set_inheritable(file: &File, inheritable: bool) -> Result<()> {
    let descriptor = file.as_raw_fd();
    // SAFETY: both `fcntl` calls take the descriptor this `Hold` owns and one
    // integer; the first reads its flags and the second writes them back.
    #[allow(unsafe_code)]
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags < 0 {
        return Err(Error::io(
            "cannot read hold descriptor flags on",
            Path::new("<descriptor>"),
            &std::io::Error::last_os_error(),
        ));
    }
    let wanted = if inheritable {
        flags & !libc::FD_CLOEXEC
    } else {
        flags | libc::FD_CLOEXEC
    };
    // SAFETY: as above: one owned descriptor and one integer flag set.
    #[allow(unsafe_code)]
    let result = unsafe { libc::fcntl(descriptor, libc::F_SETFD, wanted) };
    if result < 0 {
        return Err(Error::io(
            "cannot set hold descriptor flags on",
            Path::new("<descriptor>"),
            &std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Send `SIGKILL` to the spawned child's process group (including descendants)
/// and reap the direct child. Must be called before the child is reaped so its
/// PID/PGID cannot be reused before killing its group.
pub(crate) fn kill_process_group(child: &mut std::process::Child) {
    if let Ok(pgid) = i32::try_from(child.id()) {
        if pgid > 0 {
            // SAFETY: `child` was spawned with `process_group(0)` and has not
            // been reaped yet, so `pgid` still identifies its process group.
            #[allow(unsafe_code)]
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.wait();
}

/// Open a persistent lock file without truncating it.
///
/// The descriptor is close-on-exec: a lock is never handed to a child
/// process by inheritance (root [`Hold`](crate::Hold)s clear the flag
/// explicitly when a consumer asks for that). Close-on-exec does not cover
/// a child another thread forked but has not execed yet, which is why
/// [`LockHold`] also unlocks explicitly on drop.
pub(crate) fn open_lock(path: &Path, context: &str) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| Error::io(context, path, &e))
}

/// A held advisory lock on an open lock file.
///
/// Dropping it unlocks explicitly instead of merely closing the descriptor:
/// closing alone keeps a `flock` while a forked child still has its copy of
/// the descriptor open before exec, so a parallel thread's spawn could keep
/// a released lease or lock "held" past its release. These locks are never
/// handed to children (unlike root holds, which stay close-only so an
/// inherited descriptor keeps the root held), so releasing here cannot drop
/// a live inheritance.
#[derive(Debug)]
pub(crate) struct LockHold {
    file: File,
}

impl LockHold {
    pub(crate) fn new(file: File) -> Self {
        Self { file }
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// Unlock without closing, retrying an interrupted call.
    pub(crate) fn unlock(&self) -> std::io::Result<()> {
        unlock_file(&self.file)
    }
}

impl Drop for LockHold {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

/// Unlock `file` explicitly, retrying an interrupted call. A no-op when the
/// descriptor holds no lock.
pub(crate) fn unlock_file(file: &File) -> std::io::Result<()> {
    loop {
        match file.unlock() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Rename only if the destination is absent, without a check-then-rename race.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from =
        CString::new(from.as_os_str().as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let to =
        CString::new(to.as_os_str().as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    // SAFETY: both paths are valid NUL-terminated strings and the calls do not retain them.
    #[allow(unsafe_code)]
    let result = unsafe {
        #[cfg(target_os = "macos")]
        {
            libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL)
        }
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::canonical_uuid;
    #[test]
    fn free_space_is_available_on_a_temporary_directory() {
        let temp = crate::testing::TempDir::new("free-space").unwrap();
        assert!(super::free_space(temp.path()).is_ok());
    }

    #[test]
    fn subvolume_identity_is_canonical_and_validated() {
        assert_eq!(
            super::canonical_identity("abcdef01-2345-6789-abcd-ef0123456789:SUBVOL=257").unwrap(),
            "ABCDEF01-2345-6789-ABCD-EF0123456789:subvol=257"
        );
        for suffix in ["subvol=5", "subvol=0", "subvol=abc", "subvol=257:extra"] {
            assert!(super::canonical_identity(&format!(
                "abcdef01-2345-6789-abcd-ef0123456789:{suffix}"
            ))
            .is_err());
        }
    }

    #[test]
    fn uuid_is_canonical_and_requires_exact_shape() {
        assert_eq!(
            canonical_uuid("  abcdef01-2345-6789-abcd-ef0123456789  ").unwrap(),
            "ABCDEF01-2345-6789-ABCD-EF0123456789"
        );
        for value in [
            "",
            "abcdef0123456789abcdef0123456789",
            "abcdef01-2345-6789-abcd-ef012345678z",
            "abcdef01_2345-6789-abcd-ef0123456789",
        ] {
            assert!(canonical_uuid(value).is_err(), "{value:?}");
        }
    }
}

#[cfg(test)]
mod identity_tests {
    #[test]
    fn unsupported_identity_is_not_absent() {
        assert_eq!(
            super::unsupported_identity().unwrap_err().kind(),
            crate::ErrorKind::Unsupported
        );
    }
}
