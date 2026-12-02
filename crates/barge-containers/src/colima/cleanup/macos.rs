//! Read macOS process facts directly, without scanning or invoking a subprocess.

use std::ffi::{CStr, OsStr, OsString};
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::time::Duration;

use super::{ProcessCommand, ProcessStart, Processes};

pub(in crate::colima) struct Host;

impl Processes for Host {
    fn start_time(&mut self, pid: libc::pid_t) -> io::Result<Option<ProcessStart>> {
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is aligned writable storage of exactly `size` bytes.
        // The call does not retain it, and only a full result is read below.
        let count = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if count <= 0 {
            return absent_or_error(io::Error::last_os_error(), None);
        }
        if count != size {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: PROC_PIDTBSDINFO returned the full initialized structure.
        let info = unsafe { info.assume_init() };
        if info.pbi_pid != pid as u32
            || info.pbi_start_tvusec >= 1_000_000
            || info.pbi_start_tvsec == 0
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some(Duration::new(
            info.pbi_start_tvsec,
            (info.pbi_start_tvusec * 1_000) as u32,
        )))
    }

    fn command(&mut self, pid: libc::pid_t) -> io::Result<ProcessCommand> {
        let executable = process_executable(pid)?;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut bytes = vec![0_u8; 1 << 20];
        let mut size = bytes.len();
        // SAFETY: the MIB, size and byte buffer are writable and live for the
        // call. A null new value makes this a read-only sysctl.
        let result = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                bytes.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let args = parse_arguments(bytes.get(..size).ok_or(io::ErrorKind::InvalidData)?)?;
        Ok(ProcessCommand { executable, args })
    }

    fn kill(&mut self, pid: libc::pid_t) -> io::Result<bool> {
        // macOS signals by numeric PID. The caller rechecked its start time
        // immediately before this call. The kernel does not make that check
        // and delivery atomic.
        // SAFETY: only a positive non-system PID is accepted by the pidfile
        // reader. `kill` takes no pointers or process group here.
        if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
            Ok(true)
        } else {
            absent_or_error(io::Error::last_os_error(), false)
        }
    }
}

pub(in crate::colima) fn process_executable(pid: libc::pid_t) -> io::Result<PathBuf> {
    let mut bytes = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `bytes` is live, writable storage of exactly the supplied size.
    let count = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    // The executed vnode's path supplies evidence independent of argv[0].
    let path = CStr::from_bytes_until_nul(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

fn absent_or_error<T>(error: io::Error, absent: T) -> io::Result<T> {
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(absent)
    } else {
        Err(error)
    }
}

// KERN_PROCARGS2 returns argc, the saved exec path, NUL padding, argc
// NUL-terminated arguments, then the environment. Never interpret the tail
// as arguments or include it in errors.
fn parse_arguments(bytes: &[u8]) -> io::Result<Vec<OsString>> {
    let invalid = io::ErrorKind::InvalidData;
    let (count, data) = bytes.split_at_checked(size_of::<i32>()).ok_or(invalid)?;
    let count = i32::from_ne_bytes(count.try_into().map_err(|_| invalid)?);
    if !(1..=4096).contains(&count) {
        return Err(invalid.into());
    }
    let end_of_path = data.iter().position(|&byte| byte == 0).ok_or(invalid)?;
    let tail = &data[end_of_path..];
    let start = tail.iter().position(|&byte| byte != 0).ok_or(invalid)?;
    let args = tail[start..]
        .split_inclusive(|&byte| byte == 0)
        .take(count as usize)
        .map(|bytes| {
            bytes
                .strip_suffix(&[0])
                .map(|arg| OsString::from_vec(arg.to_vec()))
                .ok_or(invalid)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if args.len() != count as usize {
        return Err(invalid.into());
    }
    Ok(args)
}

#[cfg(test)]
#[test]
fn procargs_reads_own_argv_with_exact_boundaries() {
    let pid = libc::pid_t::try_from(std::process::id()).unwrap();
    let mut host = Host;
    assert!(host.start_time(pid).unwrap().is_some());
    let command = host.command(pid).unwrap();
    assert_eq!(command.args, std::env::args_os().collect::<Vec<_>>());
    assert_eq!(
        command.executable.canonicalize().unwrap(),
        std::env::current_exe().unwrap().canonicalize().unwrap()
    );
}
