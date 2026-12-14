//! Minimal static, zero-libc Linux container helper compiled by `build.rs`
//! and embedded in `barged`. Executes `<argv...>` directly without requiring
//! `/bin/sh`, Python, glibc, or any runtime libraries in the container image,
//! and writes the child's exact `wait4` exit code or signal to `<status-path>`.
//!
//! Usage: `/.barge-exec __exec-wait <status-path> [--landlock
//! [--landlock-abstract] [--landlock-sock=<path>]...] [--read-env] --
//! <program> [args...]` (Landlock tokens only on the native-unit path)

#![no_std]
#![no_main]

use core::arch::global_asm;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicI32, Ordering};

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    exit_group(127)
}

#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[no_mangle]
pub unsafe extern "C" fn memcpy(
    dst: *mut core::ffi::c_void,
    src: *const core::ffi::c_void,
    n: usize,
) -> *mut core::ffi::c_void {
    let d = dst.cast::<u8>();
    let s = src.cast::<u8>();
    let mut i = 0;
    while i < n {
        *d.add(i) = *s.add(i);
        i += 1;
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memset(
    dst: *mut core::ffi::c_void,
    c: core::ffi::c_int,
    n: usize,
) -> *mut core::ffi::c_void {
    let d = dst.cast::<u8>();
    let mut i = 0;
    while i < n {
        *d.add(i) = c as u8;
        i += 1;
    }
    dst
}

#[no_mangle]
pub unsafe extern "C" fn memcmp(
    a: *const core::ffi::c_void,
    b: *const core::ffi::c_void,
    n: usize,
) -> core::ffi::c_int {
    let pa = a.cast::<u8>();
    let pb = b.cast::<u8>();
    let mut i = 0;
    while i < n {
        let va = *pa.add(i);
        let vb = *pb.add(i);
        if va != vb {
            return core::ffi::c_int::from(va) - core::ffi::c_int::from(vb);
        }
        i += 1;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn bcmp(
    a: *const core::ffi::c_void,
    b: *const core::ffi::c_void,
    n: usize,
) -> core::ffi::c_int {
    memcmp(a, b, n)
}

#[no_mangle]
pub unsafe extern "C" fn strlen(s: *const core::ffi::c_char) -> usize {
    let mut p = s.cast::<u8>();
    let start = p;
    while *p != 0 {
        p = p.add(1);
    }
    p as usize - start as usize
}

#[cfg(target_arch = "x86_64")]
global_asm!(
    ".global _start",
    "_start:",
    "mov rdi, rsp",
    "and rsp, -16",
    "call {entry}",
    ".global __barge_sigreturn",
    "__barge_sigreturn:",
    "mov rax, 15",
    "syscall",
    entry = sym entry,
);

#[cfg(target_arch = "x86_64")]
extern "C" {
    fn __barge_sigreturn();
}

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".global _start",
    "_start:",
    "mov x0, sp",
    "b {entry}",
    entry = sym entry,
);

#[cfg(target_arch = "x86_64")]
mod sys {
    use core::arch::asm;

    pub const READ: usize = 0;
    pub const WRITE: usize = 1;
    pub const CLOSE: usize = 3;
    pub const LSEEK: usize = 8;
    pub const MMAP: usize = 9;
    pub const DUP3: usize = 292;
    pub const RT_SIGACTION: usize = 13;
    pub const RT_SIGPROCMASK: usize = 14;
    pub const SOCKET: usize = 41;
    pub const CONNECT: usize = 42;
    pub const SHUTDOWN: usize = 48;
    pub const CLONE: usize = 56;
    pub const EXECVE: usize = 59;
    pub const WAIT4: usize = 61;
    pub const KILL: usize = 62;
    pub const FTRUNCATE: usize = 77;
    pub const SETPGID: usize = 109;
    pub const EXIT_GROUP: usize = 231;
    pub const OPENAT: usize = 257;
    pub const PIPE2: usize = 293;
    pub const PRCTL: usize = 157;
    pub const FSTAT: usize = 5;
    pub const LANDLOCK_CREATE_RULESET: usize = 444;
    pub const LANDLOCK_ADD_RULE: usize = 445;
    pub const LANDLOCK_RESTRICT_SELF: usize = 446;

    #[inline(always)]
    pub unsafe fn syscall6(
        n: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
        a6: usize,
    ) -> isize {
        let ret: isize;
        asm!(
            "syscall",
            inlateout("rax") n => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
        ret
    }
}

#[cfg(target_arch = "aarch64")]
mod sys {
    use core::arch::asm;

    pub const FTRUNCATE: usize = 46;
    pub const OPENAT: usize = 56;
    pub const CLOSE: usize = 57;
    pub const PIPE2: usize = 59;
    pub const LSEEK: usize = 62;
    pub const MMAP: usize = 222;
    pub const DUP3: usize = 24;
    pub const READ: usize = 63;
    pub const WRITE: usize = 64;
    pub const EXIT_GROUP: usize = 94;
    pub const KILL: usize = 129;
    pub const RT_SIGACTION: usize = 134;
    pub const RT_SIGPROCMASK: usize = 135;
    pub const SETPGID: usize = 154;
    pub const SOCKET: usize = 198;
    pub const CONNECT: usize = 203;
    pub const SHUTDOWN: usize = 210;
    pub const CLONE: usize = 220;
    pub const EXECVE: usize = 221;
    pub const WAIT4: usize = 260;
    pub const PRCTL: usize = 167;
    pub const FSTAT: usize = 80;
    pub const LANDLOCK_CREATE_RULESET: usize = 444;
    pub const LANDLOCK_ADD_RULE: usize = 445;
    pub const LANDLOCK_RESTRICT_SELF: usize = 446;

    #[inline(always)]
    pub unsafe fn syscall6(
        n: usize,
        a1: usize,
        a2: usize,
        a3: usize,
        a4: usize,
        a5: usize,
        a6: usize,
    ) -> isize {
        let ret: isize;
        asm!(
            "svc 0",
            in("x8") n,
            inlateout("x0") a1 => ret,
            in("x1") a2,
            in("x2") a3,
            in("x3") a4,
            in("x4") a5,
            in("x5") a6,
            options(nostack),
        );
        ret
    }
}

const AT_FDCWD: usize = (-100_isize) as usize;
const O_WRONLY: usize = 1;
const O_CREAT: usize = 0o100;
const O_TRUNC: usize = 0o1000;
const O_CLOEXEC: usize = 0o2000000;
const O_PATH: usize = 0o10000000;
const O_NOFOLLOW: usize = 0o400000;
// `struct stat` field offsets differ per architecture; only the fields
// the pinned-socket check reads are named.
#[cfg(target_arch = "x86_64")]
const STAT_MODE_OFFSET: usize = 24;
#[cfg(target_arch = "x86_64")]
const STAT_UID_OFFSET: usize = 28;
#[cfg(target_arch = "aarch64")]
const STAT_MODE_OFFSET: usize = 16;
#[cfg(target_arch = "aarch64")]
const STAT_UID_OFFSET: usize = 20;
const S_IFMT: u32 = 0o170000;
const S_IFSOCK: u32 = 0o140000;
// Landlock values from the kernel's include/uapi/linux/landlock.h. Keep in
// step with `runs::landlock` in the daemon (the libc fallback helper).
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
const LANDLOCK_ACCESS_FS_RESOLVE_UNIX: u64 = 1 << 16;
const LANDLOCK_RULE_PATH_BENEATH: usize = 1;
const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u32 = 1;
const LANDLOCK_SCOPE_SIGNAL: u32 = 1 << 1;
const LANDLOCK_CREATE_RULESET_VERSION: usize = 1;
const PR_SET_NO_NEW_PRIVS: usize = 38;
const EOPNOTSUPP: isize = -95;
const SIGCHLD: usize = 17;
const EINTR: isize = -4;

fn exit_group(code: i32) -> ! {
    unsafe {
        sys::syscall6(sys::EXIT_GROUP, code as usize, 0, 0, 0, 0, 0);
    }
    loop {}
}

unsafe fn cstr_len(mut p: *const u8) -> usize {
    let start = p;
    while *p != 0 {
        p = p.add(1);
    }
    p as usize - start as usize
}

unsafe fn cstr_bytes<'a>(p: *const u8) -> &'a [u8] {
    core::slice::from_raw_parts(p, cstr_len(p))
}

fn write_all_checked(fd: usize, mut buf: &[u8]) -> bool {
    while !buf.is_empty() {
        let n = unsafe { sys::syscall6(sys::WRITE, fd, buf.as_ptr() as usize, buf.len(), 0, 0, 0) };
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            return false;
        }
        buf = &buf[n as usize..];
    }
    true
}

fn write_all(fd: usize, buf: &[u8]) {
    let _ = write_all_checked(fd, buf);
}

#[repr(C)]
struct SockAddrUn {
    sun_family: u16,
    sun_path: [u8; 108],
}

unsafe fn run_git_credential(argc: usize, argv: *const *const u8) -> ! {
    const AF_UNIX: usize = 1;
    const SOCK_STREAM: usize = 1;
    const SHUT_WR: usize = 1;
    const STDIN_FD: usize = 0;
    const STDOUT_FD: usize = 1;

    if argc < 4 {
        write_all(STDOUT_FD, b"quit=1\n");
        exit_group(1);
    }
    let sock_path = cstr_bytes(*argv.add(2));
    let op = cstr_bytes(*argv.add(3));
    if op != b"get" {
        exit_group(0);
    }
    if sock_path.is_empty() || sock_path.len() >= 108 {
        write_all(STDOUT_FD, b"quit=1\n");
        exit_group(1);
    }

    let mut in_buf = [0u8; 16385];
    let mut in_len: usize = 0;
    loop {
        let rem = in_buf.len() - in_len;
        if rem == 0 {
            write_all(STDOUT_FD, b"quit=1\n");
            exit_group(1);
        }
        let n = sys::syscall6(
            sys::READ,
            STDIN_FD,
            in_buf[in_len..].as_mut_ptr() as usize,
            rem,
            0,
            0,
            0,
        );
        if n == EINTR {
            continue;
        }
        if n < 0 {
            write_all(STDOUT_FD, b"quit=1\n");
            exit_group(1);
        }
        if n == 0 {
            break;
        }
        in_len += n as usize;
    }

    let sock_fd = sys::syscall6(sys::SOCKET, AF_UNIX, SOCK_STREAM, 0, 0, 0, 0);
    if sock_fd < 0 {
        write_all(STDOUT_FD, b"quit=1\n");
        exit_group(1);
    }
    let mut addr = SockAddrUn {
        sun_family: AF_UNIX as u16,
        sun_path: [0u8; 108],
    };
    addr.sun_path[..sock_path.len()].copy_from_slice(sock_path);
    let addr_len = 2 + sock_path.len() + 1;

    if sys::syscall6(
        sys::CONNECT,
        sock_fd as usize,
        (&addr as *const SockAddrUn) as usize,
        addr_len,
        0,
        0,
        0,
    ) < 0
    {
        sys::syscall6(sys::CLOSE, sock_fd as usize, 0, 0, 0, 0, 0);
        write_all(STDOUT_FD, b"quit=1\n");
        exit_group(1);
    }

    if !write_all_checked(sock_fd as usize, &in_buf[..in_len])
        || sys::syscall6(sys::SHUTDOWN, sock_fd as usize, SHUT_WR, 0, 0, 0, 0) < 0
    {
        sys::syscall6(sys::CLOSE, sock_fd as usize, 0, 0, 0, 0, 0);
        write_all(STDOUT_FD, b"quit=1\n");
        exit_group(1);
    }

    let mut out_buf = [0u8; 4096];
    loop {
        let n = sys::syscall6(
            sys::READ,
            sock_fd as usize,
            out_buf.as_mut_ptr() as usize,
            out_buf.len(),
            0,
            0,
            0,
        );
        if n == EINTR {
            continue;
        }
        if n < 0 {
            sys::syscall6(sys::CLOSE, sock_fd as usize, 0, 0, 0, 0, 0);
            write_all(STDOUT_FD, b"quit=1\n");
            exit_group(1);
        }
        if n == 0 {
            break;
        }
        if !write_all_checked(STDOUT_FD, &out_buf[..n as usize]) {
            sys::syscall6(sys::CLOSE, sock_fd as usize, 0, 0, 0, 0, 0);
            exit_group(1);
        }
    }

    sys::syscall6(sys::CLOSE, sock_fd as usize, 0, 0, 0, 0, 0);
    exit_group(0);
}

fn write_status(fd: isize, prefix: &[u8], value: i32) {
    if fd < 0 {
        return;
    }
    let fd = fd as usize;
    unsafe {
        sys::syscall6(sys::LSEEK, fd, 0, 0, 0, 0, 0);
        sys::syscall6(sys::FTRUNCATE, fd, 0, 0, 0, 0, 0);
    }
    let mut out = [0u8; 64];
    let mut len = 0;
    for &b in prefix {
        out[len] = b;
        len += 1;
    }
    let mut num = [0u8; 16];
    let mut nlen = 0;
    let mut v = if value < 0 {
        out[len] = b'-';
        len += 1;
        value.unsigned_abs()
    } else {
        value as u32
    };
    if v == 0 {
        num[0] = b'0';
        nlen = 1;
    } else {
        while v > 0 {
            num[nlen] = b'0' + (v % 10) as u8;
            nlen += 1;
            v /= 10;
        }
    }
    while nlen > 0 {
        nlen -= 1;
        out[len] = num[nlen];
        len += 1;
    }
    out[len] = b'\n';
    len += 1;
    write_all(fd, &out[..len]);
}

unsafe fn exec_with_path(
    program: *const u8,
    child_argv: *const *const u8,
    envp: *const *const u8,
) -> isize {
    let prog = cstr_bytes(program);
    if prog.contains(&b'/') {
        return sys::syscall6(
            sys::EXECVE,
            program as usize,
            child_argv as usize,
            envp as usize,
            0,
            0,
            0,
        );
    }

    // Walk PATH from envp to resolve bare program names without a shell.
    let mut path_val: &[u8] = b"/usr/local/bin:/usr/bin:/bin";
    let mut cur = envp;
    while !(*cur).is_null() {
        let entry = cstr_bytes(*cur);
        if entry.len() > 5 && &entry[..5] == b"PATH=" {
            path_val = &entry[5..];
            break;
        }
        cur = cur.add(1);
    }

    let mut last_err: isize = -2; // ENOENT
    let mut buf = [0u8; 4096];
    let mut start = 0;
    while start <= path_val.len() {
        let mut end = start;
        while end < path_val.len() && path_val[end] != b':' {
            end += 1;
        }
        let dir = &path_val[start..end];
        let need = dir.len() + usize::from(!dir.is_empty()) + prog.len() + 1;
        if need <= buf.len() {
            let mut pos = 0;
            if !dir.is_empty() {
                buf[..dir.len()].copy_from_slice(dir);
                pos = dir.len();
                buf[pos] = b'/';
                pos += 1;
            }
            buf[pos..pos + prog.len()].copy_from_slice(prog);
            pos += prog.len();
            buf[pos] = 0;
            let err = sys::syscall6(
                sys::EXECVE,
                buf.as_ptr() as usize,
                child_argv as usize,
                envp as usize,
                0,
                0,
                0,
            );
            if err != -2 && err != -20 {
                // Keep first non-ENOENT/ENOTDIR error (e.g. EACCES).
                last_err = err;
            }
        }
        if end == path_val.len() {
            break;
        }
        start = end + 1;
    }
    last_err
}

const SIGINT: usize = 2;
const SIGTERM: usize = 15;
const SIG_BLOCK: usize = 0;
const SIG_UNBLOCK: usize = 1;
const SA_RESTART: usize = 0x1000_0000;
#[cfg(target_arch = "x86_64")]
const SA_RESTORER: usize = 0x0400_0000;

static CHILD_PGID: AtomicI32 = AtomicI32::new(0);

#[repr(C)]
struct KernelSigAction {
    sa_handler: usize,
    sa_flags: usize,
    sa_restorer: usize,
    sa_mask: u64,
}

extern "C" fn forward_signal(sig: i32) {
    let pgid = CHILD_PGID.load(Ordering::SeqCst);
    if pgid > 0 {
        unsafe {
            // Forward to the child's entire process group so both the command
            // and its descendants receive the termination signal cleanly.
            let r = sys::syscall6(sys::KILL, (-pgid) as usize, sig as usize, 0, 0, 0, 0);
            if r < 0 {
                sys::syscall6(sys::KILL, pgid as usize, sig as usize, 0, 0, 0, 0);
            }
        }
    }
}

unsafe fn set_sigmask(how: usize, mask: u64) {
    sys::syscall6(
        sys::RT_SIGPROCMASK,
        how,
        (&mask as *const u64) as usize,
        0,
        8,
        0,
        0,
    );
}

unsafe fn set_signal_handler(sig: usize, handler: usize) {
    #[cfg(target_arch = "x86_64")]
    let act = if handler == 0 {
        KernelSigAction {
            sa_handler: 0,
            sa_flags: 0,
            sa_restorer: 0,
            sa_mask: 0,
        }
    } else {
        KernelSigAction {
            sa_handler: handler,
            sa_flags: SA_RESTART | SA_RESTORER,
            sa_restorer: __barge_sigreturn as *const () as usize,
            sa_mask: 0,
        }
    };
    #[cfg(target_arch = "aarch64")]
    let act = KernelSigAction {
        sa_handler: handler,
        sa_flags: if handler == 0 { 0 } else { SA_RESTART },
        sa_restorer: 0,
        sa_mask: 0,
    };
    sys::syscall6(
        sys::RT_SIGACTION,
        sig,
        (&act as *const KernelSigAction) as usize,
        0,
        8,
        0,
        0,
    );
}

/// Allocate anonymous writable memory for the sidecar bytes or envp pointers.
unsafe fn anonymous_memory(len: usize) -> Option<*mut u8> {
    const PROT_READ_WRITE: usize = 3;
    const MAP_PRIVATE_ANONYMOUS: usize = 0x22;
    let address = sys::syscall6(
        sys::MMAP, 0, len, PROT_READ_WRITE, MAP_PRIVATE_ANONYMOUS, usize::MAX, 0,
    );
    (address > 0).then_some(address as *mut u8)
}

fn read_exact(fd: usize, mut bytes: &mut [u8]) -> bool {
    while !bytes.is_empty() {
        // SAFETY: the writable slice is valid for the length passed to read.
        let n = unsafe {
            sys::syscall6(sys::READ, fd, bytes.as_mut_ptr() as usize, bytes.len(), 0, 0, 0)
        };
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            return false;
        }
        bytes = &mut bytes[n as usize..];
    }
    true
}

/// Read NUL-delimited KEY=VALUE entries from the launcher's private stdin.
/// Build a new envp with staged overrides taking precedence over image env.
unsafe fn staged_env(inherited: *const *const u8) -> Option<*const *const u8> {
    let mut header = [0; 8];
    if !read_exact(0, &mut header) {
        return None;
    }
    let len = usize::try_from(u64::from_le_bytes(header)).ok()?;
    if len > isize::MAX as usize {
        return None;
    }
    let bytes = core::slice::from_raw_parts_mut(anonymous_memory(len)?, len);
    if !read_exact(0, bytes) {
        return None;
    }
    let records = bytes.strip_suffix(&[0])?;
    let staged_count = bytes.iter().filter(|byte| **byte == 0).count();
    let mut inherited_count = 0;
    while !(*inherited.add(inherited_count)).is_null() {
        inherited_count += 1;
    }
    let capacity = (staged_count + inherited_count + 1)
        .checked_mul(core::mem::size_of::<*const u8>())?;
    let env = anonymous_memory(capacity)?.cast::<*const u8>();
    let mut count = 0;
    for record in records.split(|byte| *byte == 0) {
        record.iter().position(|byte| *byte == b'=')?;
        *env.add(count) = record.as_ptr();
        count += 1;
    }
    for i in 0..inherited_count {
        let entry = *inherited.add(i);
        let key = env_key(cstr_bytes(entry));
        let overridden = (0..staged_count).any(|j| env_key(cstr_bytes(*env.add(j))) == key);
        if !overridden {
            *env.add(count) = entry;
            count += 1;
        }
    }
    *env.add(count) = core::ptr::null();
    Some(env)
}

fn env_key(entry: &[u8]) -> &[u8] {
    entry.split(|byte| *byte == b'=').next().unwrap_or_default()
}

/// Add one path-beneath rule for an already-open parent descriptor.
/// Returns 0, or a negative errno.
unsafe fn landlock_add_rule_fd(ruleset_fd: isize, access: u64, parent_fd: isize) -> isize {
    let mut rule = [0u8; 16];
    rule[..8].copy_from_slice(&access.to_ne_bytes());
    rule[8..12].copy_from_slice(&(parent_fd as i32).to_ne_bytes());
    sys::syscall6(
        sys::LANDLOCK_ADD_RULE,
        ruleset_fd as usize,
        LANDLOCK_RULE_PATH_BENEATH,
        rule.as_ptr() as usize,
        0,
        0,
        0,
    )
}

/// Add one path-beneath rule naming `path` itself (`O_PATH` descriptor).
/// Returns 0, or a negative errno.
unsafe fn landlock_add_rule(ruleset_fd: isize, access: u64, path: *const u8) -> isize {
    let parent_fd = sys::syscall6(
        sys::OPENAT,
        AT_FDCWD,
        path as usize,
        O_PATH | O_CLOEXEC,
        0,
        0,
        0,
    );
    if parent_fd < 0 {
        return parent_fd;
    }
    let added = landlock_add_rule_fd(ruleset_fd, access, parent_fd);
    sys::syscall6(sys::CLOSE, parent_fd as usize, 0, 0, 0, 0, 0);
    added
}

unsafe fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_ne_bytes(value)
}

unsafe fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut value = [0u8; 4];
    value.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_ne_bytes(value)
}

/// Open one granted socket `O_NOFOLLOW` and verify the descriptor still
/// names the pinned socket (socket type plus device/inode/owner).
/// Returns the descriptor, or -1 for no grant: the path vanished, is a
/// symlink, is not a socket, or its identity differs from the pin.
unsafe fn open_pinned_socket(path: *const u8, dev: u64, ino: u64, uid: u64) -> isize {
    let fd = sys::syscall6(
        sys::OPENAT,
        AT_FDCWD,
        path as usize,
        O_PATH | O_CLOEXEC | O_NOFOLLOW,
        0,
        0,
        0,
    );
    if fd < 0 {
        return -1;
    }
    let mut stat = [0u8; 144];
    let stated = sys::syscall6(sys::FSTAT, fd as usize, stat.as_mut_ptr() as usize, 0, 0, 0, 0);
    let pinned = stated == 0
        && (read_u32(&stat, STAT_MODE_OFFSET) & S_IFMT) == S_IFSOCK
        && read_u64(&stat, 0) == dev
        && read_u64(&stat, 8) == ino
        && u64::from(read_u32(&stat, STAT_UID_OFFSET)) == uid;
    if pinned {
        fd
    } else {
        sys::syscall6(sys::CLOSE, fd as usize, 0, 0, 0, 0, 0);
        -1
    }
}

/// Parse one decimal field at `bytes[start..]` up to ':'; returns the
/// value and the offset just past the colon.
fn parse_decimal_field(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut value: u64 = 0;
    let mut idx = start;
    while idx < bytes.len() && bytes[idx] != b':' {
        let digit = bytes[idx].checked_sub(b'0')?;
        if digit > 9 {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(digit))?;
        idx += 1;
    }
    if idx == start || idx >= bytes.len() {
        return None;
    }
    Some((value, idx + 1))
}

/// Restrict this (child) process: handled rights are `REFER` (allowed on
/// `/`, so cross-directory rename keeps working) and `RESOLVE_UNIX`
/// (allowed only on each named socket, pinned by identity and rechecked
/// on the opened descriptor), with signal scoping always and
/// abstract-socket scoping when asked. A named socket that does not
/// exist, is a symlink, or no longer matches its pin gets no rule.
/// Returns 0, or a negative errno; the caller reports it as a spawn
/// error and the workload never runs unrestricted.
unsafe fn apply_landlock(
    sockets: &[usize],
    identities: &[(u64, u64, u64)],
    scope_abstract: bool,
) -> isize {
    let abi = sys::syscall6(
        sys::LANDLOCK_CREATE_RULESET,
        0,
        0,
        LANDLOCK_CREATE_RULESET_VERSION,
        0,
        0,
        0,
    );
    if abi < 0 {
        return abi;
    }
    if abi < 9 {
        return EOPNOTSUPP;
    }
    let mut attr = [0u8; 24];
    attr[..8].copy_from_slice(
        &(LANDLOCK_ACCESS_FS_REFER | LANDLOCK_ACCESS_FS_RESOLVE_UNIX).to_ne_bytes(),
    );
    let scoped = LANDLOCK_SCOPE_SIGNAL
        | if scope_abstract {
            LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET
        } else {
            0
        };
    attr[16..20].copy_from_slice(&scoped.to_ne_bytes());
    // Size 20 is the ABI 6..=9 ruleset form (through `scoped`); newer
    // kernels zero-fill the fields beyond it.
    let fd = sys::syscall6(
        sys::LANDLOCK_CREATE_RULESET,
        attr.as_ptr() as usize,
        20,
        0,
        0,
        0,
        0,
    );
    if fd < 0 {
        return fd;
    }
    let mut result = landlock_add_rule(fd, LANDLOCK_ACCESS_FS_REFER, c"/".as_ptr() as *const u8);
    if result == 0 {
        for (index, &socket) in sockets.iter().enumerate() {
            let (ino, dev, uid) = identities[index];
            let parent_fd = open_pinned_socket(socket as *const u8, dev, ino, uid);
            if parent_fd < 0 {
                continue;
            }
            let added = landlock_add_rule_fd(fd, LANDLOCK_ACCESS_FS_RESOLVE_UNIX, parent_fd);
            sys::syscall6(sys::CLOSE, parent_fd as usize, 0, 0, 0, 0, 0);
            if added != 0 {
                result = added;
                break;
            }
        }
    }
    if result == 0 {
        result = sys::syscall6(sys::PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0, 0);
    }
    if result == 0 {
        result = sys::syscall6(sys::LANDLOCK_RESTRICT_SELF, fd as usize, 0, 0, 0, 0, 0);
    }
    sys::syscall6(sys::CLOSE, fd as usize, 0, 0, 0, 0, 0);
    result
}

extern "C" fn entry(stack: *const usize) -> ! {
    unsafe {
        let argc = *stack;
        let argv = stack.add(1) as *const *const u8;
        let envp = argv.add(argc + 1);

        // Dispatch:
        // - argv[1]="__git-credential": argv[2]=sock_path, argv[3]=op
        // - argv[1]="__exec-wait": argv[2]=status_path, argv[3]="--", argv[4..]=cmd
        if argc < 2 {
            exit_group(127);
        }
        let sub = cstr_bytes(*argv.add(1));
        if sub == b"__git-credential" {
            run_git_credential(argc, argv);
        }
        if argc < 5 || sub != b"__exec-wait" {
            exit_group(127);
        }
        let status_path = *argv.add(2);
        // Optional Landlock tokens (native-unit path only), then the
        // optional --read-env, then `--` and the program.
        let mut idx = 3usize;
        let mut landlock = false;
        let mut scope_abstract = false;
        let mut landlock_sockets = [0usize; 16];
        // (ino, dev, uid) pins parallel to `landlock_sockets`.
        let mut landlock_identities = [(0u64, 0u64, 0u64); 16];
        let mut landlock_socket_count = 0usize;
        while idx < argc {
            let token = cstr_bytes(*argv.add(idx));
            if token == b"--landlock" {
                landlock = true;
            } else if token == b"--landlock-abstract" {
                scope_abstract = true;
            } else if token.len() > 16 && &token[..16] == b"--landlock-sock=" {
                // `--landlock-sock=<ino>:<dev>:<uid>:<path>`; malformed
                // tokens grant nothing. The path continues the token's
                // own C string after the third colon.
                if landlock_socket_count < landlock_sockets.len() {
                    let parse_three = |bytes: &[u8]| -> Option<((u64, u64, u64), usize)> {
                        let (ino, at) = parse_decimal_field(bytes, 0)?;
                        let (dev, at) = parse_decimal_field(bytes, at)?;
                        let (uid, at) = parse_decimal_field(bytes, at)?;
                        Some(((ino, dev, uid), at))
                    };
                    if let Some((identity, path_offset)) =
                        parse_three(&token[16..])
                    {
                        landlock_sockets[landlock_socket_count] =
                            *argv.add(idx) as usize + 16 + path_offset;
                        landlock_identities[landlock_socket_count] = identity;
                        landlock_socket_count += 1;
                    }
                }
            } else {
                break;
            }
            idx += 1;
        }
        let read_env = idx < argc && cstr_bytes(*argv.add(idx)) == b"--read-env";
        let sep = idx + usize::from(read_env);
        if argc <= sep + 1 || cstr_bytes(*argv.add(sep)) != b"--" {
            exit_group(127);
        }
        let child_argv = argv.add(sep + 1);
        let program = *child_argv;

        // Open the status file before spawning the child (O_CLOEXEC keeps it
        // out of the child process).
        let status_fd = sys::syscall6(
            sys::OPENAT,
            AT_FDCWD,
            status_path as usize,
            O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC,
            0o600,
            0,
            0,
        );

        let envp = if read_env {
            let Some(env) = staged_env(envp) else {
                if status_fd >= 0 {
                    write_all(status_fd as usize, b"spawn_error cannot read staged container environment\n");
                }
                exit_group(127);
            };
            // The workload normally sees EOF on stdin. Give it /dev/null
            // even if the engine keeps the attach pipe open after the frame.
            let fd = sys::syscall6(
                sys::OPENAT, AT_FDCWD, c"/dev/null".as_ptr() as usize, 0, 0, 0, 0,
            );
            if fd < 0 || sys::syscall6(sys::DUP3, fd as usize, 0, 0, 0, 0, 0) < 0 {
                exit_group(127);
            }
            sys::syscall6(sys::CLOSE, fd as usize, 0, 0, 0, 0, 0);
            env
        } else {
            envp
        };

        let mut err_pipe = [-1_i32; 2];
        let has_pipe =
            sys::syscall6(sys::PIPE2, err_pipe.as_mut_ptr() as usize, O_CLOEXEC, 0, 0, 0, 0) == 0;
        let mut sync_pipe = [-1_i32; 2];
        let has_sync =
            sys::syscall6(sys::PIPE2, sync_pipe.as_mut_ptr() as usize, O_CLOEXEC, 0, 0, 0, 0) == 0;

        // Block SIGTERM/SIGINT across `clone` and handler/pgid setup so neither
        // parent nor child can lose or mishandle a signal during startup.
        let fwd_mask: u64 = (1_u64 << (SIGTERM - 1)) | (1_u64 << (SIGINT - 1));
        set_sigmask(SIG_BLOCK, fwd_mask);
        let handler = forward_signal as *const () as usize;
        set_signal_handler(SIGTERM, handler);
        set_signal_handler(SIGINT, handler);

        let pid = sys::syscall6(sys::CLONE, SIGCHLD, 0, 0, 0, 0, 0);
        if pid < 0 {
            write_status(status_fd, b"spawn_error errno ", (-pid) as i32);
            exit_group(127);
        }

        if pid == 0 {
            // Place the command in its own process group, restore default
            // signal handlers, and unblock SIGTERM/SIGINT before signaling
            // readiness to the parent.
            sys::syscall6(sys::SETPGID, 0, 0, 0, 0, 0, 0);
            set_signal_handler(SIGTERM, 0);
            set_signal_handler(SIGINT, 0);
            set_sigmask(SIG_UNBLOCK, fwd_mask);
            if has_sync {
                sys::syscall6(sys::CLOSE, sync_pipe[0] as usize, 0, 0, 0, 0, 0);
                sys::syscall6(sys::CLOSE, sync_pipe[1] as usize, 0, 0, 0, 0, 0);
            }
            if has_pipe {
                sys::syscall6(sys::CLOSE, err_pipe[0] as usize, 0, 0, 0, 0, 0);
            }
            let err = if landlock {
                let restricted =
                    apply_landlock(
                        &landlock_sockets[..landlock_socket_count],
                        &landlock_identities[..landlock_socket_count],
                        scope_abstract,
                    );
                if restricted == 0 {
                    exec_with_path(program, child_argv, envp)
                } else {
                    restricted
                }
            } else {
                exec_with_path(program, child_argv, envp)
            };
            if has_pipe {
                let code = (-err) as i32;
                let bytes = code.to_ne_bytes();
                write_all(err_pipe[1] as usize, &bytes);
            }
            exit_group(127);
        }

        // Race-free process group setup: wait for the child to finish restoring
        // SIG_DFL and unblocking signals before unblocking our own handler so
        // any pending SIGTERM/SIGINT is immediately forwarded to `-pid`.
        sys::syscall6(sys::SETPGID, pid as usize, pid as usize, 0, 0, 0, 0);
        CHILD_PGID.store(pid as i32, Ordering::SeqCst);
        // The command leads its own group, so this pid is the group barged
        // inspects for a service's listeners. The exit report replaces it.
        write_status(status_fd, b"started ", pid as i32);
        if has_sync {
            sys::syscall6(sys::CLOSE, sync_pipe[1] as usize, 0, 0, 0, 0, 0);
            let mut byte = [0u8; 1];
            loop {
                let r = sys::syscall6(
                    sys::READ,
                    sync_pipe[0] as usize,
                    byte.as_mut_ptr() as usize,
                    1,
                    0,
                    0,
                    0,
                );
                if r == EINTR {
                    continue;
                }
                break;
            }
            sys::syscall6(sys::CLOSE, sync_pipe[0] as usize, 0, 0, 0, 0, 0);
        }
        set_sigmask(SIG_UNBLOCK, fwd_mask);

        if has_pipe {
            sys::syscall6(sys::CLOSE, err_pipe[1] as usize, 0, 0, 0, 0, 0);
        }

        let mut wstatus: i32 = 0;
        loop {
            let r = sys::syscall6(
                sys::WAIT4,
                pid as usize,
                (&mut wstatus as *mut i32) as usize,
                0,
                0,
                0,
                0,
            );
            if r == EINTR {
                continue;
            }
            break;
        }
        CHILD_PGID.store(0, Ordering::SeqCst);

        let mut exec_errno_buf = [0u8; 4];
        let mut exec_failed = false;
        if has_pipe {
            let n = sys::syscall6(
                sys::READ,
                err_pipe[0] as usize,
                exec_errno_buf.as_mut_ptr() as usize,
                4,
                0,
                0,
                0,
            );
            sys::syscall6(sys::CLOSE, err_pipe[0] as usize, 0, 0, 0, 0, 0);
            if n == 4 {
                exec_failed = true;
            }
        }

        if exec_failed {
            let errno = i32::from_ne_bytes(exec_errno_buf);
            write_status(status_fd, b"spawn_error errno ", errno);
            if status_fd >= 0 {
                sys::syscall6(sys::CLOSE, status_fd as usize, 0, 0, 0, 0, 0);
            }
            exit_group(127);
        }

        let sig = wstatus & 0x7f;
        let exit_code = if sig == 0 {
            let code = (wstatus >> 8) & 0xff;
            write_status(status_fd, b"exit ", code);
            code
        } else {
            write_status(status_fd, b"signal ", sig);
            128 + sig
        };

        if status_fd >= 0 {
            sys::syscall6(sys::CLOSE, status_fd as usize, 0, 0, 0, 0, 0);
        }
        exit_group(exit_code);
    }
}
