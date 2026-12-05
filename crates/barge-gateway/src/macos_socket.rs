//! Listening-state probe via macOS libproc. SO_ACCEPTCONN is unsupported.

use std::io;
use std::os::fd::RawFd;

// Public sys/proc_info.h, struct socket_fdinfo / PROC_PIDFDSOCKETINFO_SIZE.
// Offsets are from the Effigy gateway's socket inspection on the macOS SDK.
const PROC_PIDFDSOCKETINFO: i32 = 3;
const SOCKET_FDINFO_SIZE: i32 = 792;
const SOI_KIND: usize = 24 + 232;
const TCPSI_STATE: usize = 24 + 240 + 80;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_LISTEN: i32 = 1;

pub(crate) fn is_tcp_listener(fd: RawFd) -> io::Result<bool> {
    let pid = i32::try_from(std::process::id()).map_err(io::Error::other)?;
    let mut record = [0; SOCKET_FDINFO_SIZE as usize];
    nix::errno::Errno::clear();
    // SAFETY: record is writable for the supplied length and the synchronous
    // call does not retain its pointer. The kernel validates pid and fd.
    let read = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            record.as_mut_ptr().cast(),
            SOCKET_FDINFO_SIZE,
        )
    };
    if read == 0 && nix::errno::Errno::last_raw() != 0 {
        return Err(io::Error::last_os_error());
    }
    if read != SOCKET_FDINFO_SIZE {
        return Err(crate::listener_handoff::invalid(format!(
            "macOS socket inspection returned {read} bytes, expected {SOCKET_FDINFO_SIZE}"
        )));
    }
    let field = |offset| {
        let bytes: [u8; 4] = record[offset..offset + 4]
            .try_into()
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>(i32::from_ne_bytes(bytes))
    };
    Ok(field(SOI_KIND)? == SOCKINFO_TCP && field(TCPSI_STATE)? == TSI_S_LISTEN)
}
