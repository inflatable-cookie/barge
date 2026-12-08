//! APFS volume identity on macOS: `getattrlist` with `ATTR_VOL_UUID`.

#![allow(unsafe_code)]

pub(super) mod ram;

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::error::{Error, Result};

use super::{canonical_uuid, HostLoad, MemoryPressure};

/// Live host memory, pressure and load on macOS.
pub(super) fn host_load() -> HostLoad {
    HostLoad {
        mem_available_bytes: available_memory_bytes(),
        mem_total_bytes: memory_bytes(),
        mem_pressure: None,
        pressure_level: memory_pressure_level(),
        load_per_core: load_per_core(),
    }
}

/// Available memory in bytes via `host_statistics64`: free + inactive + purgeable.
fn available_memory_bytes() -> Option<u64> {
    // SAFETY: sysconf(_SC_PAGESIZE) has no preconditions.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(page_size).ok().filter(|&s| s > 0)?;

    unsafe extern "C" {
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }

    // SAFETY: mach_host_self() returns a send right to the host port;
    // host_statistics64 writes into the zeroed vm_statistics64 struct;
    // mach_port_deallocate releases the send right.
    #[allow(deprecated)]
    let (status, stat) = unsafe {
        let host = libc::mach_host_self();
        let mut stat: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let status = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stat).cast::<libc::integer_t>(),
            &mut count,
        );
        mach_port_deallocate(libc::mach_task_self(), host);
        (status, stat)
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    let pages = u64::from(stat.free_count)
        .saturating_add(u64::from(stat.inactive_count))
        .saturating_add(u64::from(stat.purgeable_count));
    pages.checked_mul(page_size)
}

/// macOS VM memory pressure level from `kern.memorystatus_vm_pressure_level`.
fn memory_pressure_level() -> Option<MemoryPressure> {
    const NOTE_MEMORYSTATUS_PRESSURE_NORMAL: i32 = 1;
    const NOTE_MEMORYSTATUS_PRESSURE_WARN: i32 = 2;
    const NOTE_MEMORYSTATUS_PRESSURE_CRITICAL: i32 = 4;

    let mut level: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // SAFETY: NUL-terminated sysctl name, output buffer matches len, null newp is read-only.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || len != size_of::<libc::c_int>() {
        return None;
    }
    match level {
        NOTE_MEMORYSTATUS_PRESSURE_NORMAL => Some(MemoryPressure::Normal),
        NOTE_MEMORYSTATUS_PRESSURE_WARN => Some(MemoryPressure::Warn),
        NOTE_MEMORYSTATUS_PRESSURE_CRITICAL => Some(MemoryPressure::Critical),
        _ => None,
    }
}

/// 1-minute load average divided by online CPU cores.
fn load_per_core() -> Option<f64> {
    let cores = std::thread::available_parallelism().ok()?.get();
    if cores == 0 {
        return None;
    }
    let mut samples = [0.0_f64; 1];
    // SAFETY: samples has space for 1 f64 element.
    let count = unsafe { libc::getloadavg(samples.as_mut_ptr(), 1) };
    if count < 1 || !samples[0].is_finite() || samples[0] < 0.0 {
        return None;
    }
    Some(samples[0] / cores as f64)
}

/// Total physical memory in bytes.
pub(super) fn memory_bytes() -> Option<u64> {
    let mut bytes = 0_u64;
    let mut len = size_of::<u64>();
    // SAFETY: the name is NUL-terminated, the output has room for len bytes,
    // and a null new value makes this a read.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && len == size_of::<u64>()).then_some(bytes)
}

/// The volume UUID that owns `mount`.
///
/// `Ok(None)` means the fact could not be read: the path is absent, or the
/// caller may not ask. Barge treats that as "unknown", never as a match.
pub fn volume_uuid(mount: &Path) -> Result<Option<String>> {
    let c_path = CString::new(mount.as_os_str().as_bytes())
        .map_err(|_| Error::usage(format!("path {} contains a NUL byte", mount.display())))?;
    let canonical = match std::fs::canonicalize(mount) {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    // SAFETY: statfs is a plain C output structure and accepts zero initialization.
    let mut status: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is terminated and status is a valid output buffer.
    if unsafe { libc::statfs(c_path.as_ptr(), &mut status) } != 0 {
        return Ok(None);
    }
    // SAFETY: statfs supplies a terminated mount-name array.
    let mounted = unsafe { std::ffi::CStr::from_ptr(status.f_mntonname.as_ptr()) };
    let mounted = Path::new(std::ffi::OsStr::from_bytes(mounted.to_bytes()));
    if std::fs::canonicalize(mounted).ok().as_deref() != Some(canonical.as_path()) {
        return Ok(None);
    }
    let attributes = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buffer = [0_u8; 40];
    // SAFETY: `getattrlist` writes at most `buffer.len()` bytes into `buffer`,
    // reads one `attrlist` from `attributes`, and takes a NUL-terminated path
    // that outlives the call.
    let result = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            &attributes as *const libc::attrlist as *mut libc::c_void,
            buffer.as_mut_ptr().cast::<libc::c_void>(),
            buffer.len(),
            0,
        )
    };
    if result != 0 {
        let source = std::io::Error::last_os_error();
        return match source.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENOTDIR) | Some(libc::EACCES) | Some(libc::EPERM) => {
                Ok(None)
            }
            _ => Err(Error::io(
                "cannot read the volume identity at",
                mount,
                &source,
            )),
        };
    }
    // The returned attribute buffer starts with its total length, then the
    // 16-byte UUID for `ATTR_VOL_UUID`.
    let length = u32::from_ne_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
    if length < 20 {
        return Ok(None);
    }
    let mut uuid = [0_u8; 16];
    uuid.copy_from_slice(&buffer[4..20]);
    if uuid.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    let text = format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        uuid[0],
        uuid[1],
        uuid[2],
        uuid[3],
        uuid[4],
        uuid[5],
        uuid[6],
        uuid[7],
        uuid[8],
        uuid[9],
        uuid[10],
        uuid[11],
        uuid[12],
        uuid[13],
        uuid[14],
        uuid[15]
    );
    Ok(canonical_uuid(&text).ok())
}

/// Whether the volume at `mount` enforces ownership, or `None` when the path
/// is absent or its mount flags cannot be read. A present volume that reports
/// `Some(false)` still mounts `noowners`: it predates the ownership-enforcing
/// remount new managed volumes get. Linux tmpfs enforces ownership already
/// and never reports this through the seam.
pub fn volume_owners_enforced(mount: &Path) -> Result<Option<bool>> {
    if std::fs::symlink_metadata(mount).is_err() {
        return Ok(None);
    }
    let c_path = CString::new(mount.as_os_str().as_bytes())
        .map_err(|_| Error::usage(format!("path {} contains a NUL byte", mount.display())))?;
    // SAFETY: statfs is a plain C output structure and accepts zero initialization.
    let mut status: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is terminated and status is a valid output buffer.
    if unsafe { libc::statfs(c_path.as_ptr(), &mut status) } != 0 {
        return Ok(None);
    }
    Ok(Some(
        (status.f_flags & (libc::MNT_IGNORE_OWNERSHIP as u32)) == 0,
    ))
}

/// Read the current console session's lock flag. No session or malformed flag
/// is unknown; the WindowServer omits the flag when the session is unlocked.
pub(super) fn console_lock_state() -> crate::run::LockState {
    use crate::run::LockState;
    use std::ffi::{c_char, c_void};
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            allocator: *const c_void,
            text: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(value: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(value: *const c_void) -> u8;
        fn CFRelease(value: *const c_void);
    }
    // SAFETY: Core Foundation owns the returned objects; the dictionary value
    // is borrowed until the dictionary is released and checked before reading.
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return LockState::Unknown;
        }
        let key = CFStringCreateWithCString(
            std::ptr::null(),
            c"CGSSessionScreenIsLocked".as_ptr(),
            0x0800_0100,
        );
        if key.is_null() {
            CFRelease(dict);
            return LockState::Unknown;
        }
        let value = CFDictionaryGetValue(dict, key);
        let state = if value.is_null() {
            LockState::Unlocked
        } else if CFGetTypeID(value) != CFBooleanGetTypeID() {
            LockState::Unknown
        } else if CFBooleanGetValue(value) != 0 {
            LockState::Locked
        } else {
            LockState::Unlocked
        };
        CFRelease(key);
        CFRelease(dict);
        state
    }
}

const IOPOL_TYPE_DISK: libc::c_int = 0;
const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
// `taskpolicy -d utility` resolves to 4 on macOS 27 (verified with
// `getiopolicy_np` after `taskpolicy -d <name>`: default 0, passive 2,
// throttle 3, utility 4, standard 5). Apple has renumbered these before, so a
// set that does not read back as utility restores the previous policy.
const IOPOL_UTILITY: libc::c_int = 4;

unsafe extern "C" {
    fn getiopolicy_np(iotype: libc::c_int, scope: libc::c_int) -> libc::c_int;
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

/// Set `IOPOL_UTILITY` on the current process and return its previous policy.
///
/// Utility (not throttle): a throttled maintain starved indefinitely on a busy
/// Stash volume in 2026-12, blocking in `open()` while holding `maintain.lock`.
/// Utility still yields to interactive I/O without starving background work.
pub(super) fn set_low_io_priority() -> Option<libc::c_int> {
    // SAFETY: `getiopolicy_np` and `setiopolicy_np` take plain integer enum constants.
    unsafe {
        let previous = getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS);
        if previous < 0 || previous == IOPOL_UTILITY {
            return None;
        }
        if setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY) == 0
            && getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS) == IOPOL_UTILITY
        {
            Some(previous)
        } else {
            let _ = setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, previous);
            None
        }
    }
}

pub(super) fn restore_io_priority(previous: libc::c_int) {
    // SAFETY: `previous` came from a valid `getiopolicy_np` call on the same scope.
    unsafe {
        let _ = setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn low_io_priority_sets_utility_and_restores_previous_policy() {
        // SAFETY: `getiopolicy_np` reads the current process disk I/O policy.
        let initial = unsafe { getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS) };
        assert!(initial >= 0);
        {
            let _guard = crate::os::low_io_priority();
            // SAFETY: `getiopolicy_np` reads the active process disk I/O policy.
            let active = unsafe { getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS) };
            // Utility, never throttle: throttle starved maintain on a busy disk.
            assert_eq!(active, IOPOL_UTILITY);
        }
        // SAFETY: `getiopolicy_np` verifies restoration after the guard drops.
        let restored = unsafe { getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS) };
        assert_eq!(restored, initial);
    }

    #[test]
    fn a_missing_path_has_no_identity() {
        let path = PathBuf::from("/nonexistent-barge-identity-probe");
        assert_eq!(volume_uuid(&path).ok(), Some(None));
    }

    #[test]
    fn host_load_reports_memory_pressure_and_load() {
        let load = host_load();
        let total = load.mem_total_bytes.expect("macOS reports total memory");
        let avail = load
            .mem_available_bytes
            .expect("macOS reports available memory");
        assert!(total > 0);
        assert!(avail > 0 && avail <= total);
        assert!(load.pressure_level.is_some());
        let lpc = load.load_per_core.expect("macOS reports loadavg");
        assert!(lpc.is_finite() && lpc >= 0.0);
    }
}
