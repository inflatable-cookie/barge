//! Landlock layer for native runs under `runs.isolation: "unit"`.
//!
//! The transient unit hides barged's paths with mounts, but a run could
//! still signal barged and connect to pathname sockets that no hide covers.
//! The exec helper inside the unit therefore restricts the workload child
//! before exec with an in-process Landlock ruleset:
//!
//! - `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` (ABI 9) is handled, with an allow
//!   rule only for each socket the run legitimately needs ([`policy`]).
//!   Connects to sockets created outside the run's domain are denied
//!   (`EACCES`); sockets the run creates itself stay reachable.
//! - `LANDLOCK_SCOPE_SIGNAL` keeps the run from signalling processes
//!   outside its domain, `barged` included (`EPERM`).
//! - `LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET` keeps it from connecting to
//!   abstract sockets created outside the domain, unless an allowed
//!   socket is itself abstract (then scoping would break the run).
//! - `LANDLOCK_ACCESS_FS_REFER` is handled and allowed on `/`, because
//!   handling any filesystem right otherwise denies cross-directory
//!   link/rename (`EXDEV`) everywhere.
//!
//! Below ABI 9 the layer cannot be applied, so native runs are refused
//! (fail closed, like the unit probe) rather than run with the unit alone.
//! The daemon checks the ABI in the isolation probe; the helpers check
//! again before exec. The static container helper carries its own copy of
//! these syscalls (`exec_helper_linux.rs`); keep the two in step.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

/// The socket allow-list and scoping choices for one native run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LandlockPolicy {
    /// Pathname unix sockets the workload may connect to.
    pub sockets: Vec<PathBuf>,
    /// Whether to scope abstract unix sockets to the run's domain.
    pub scope_abstract: bool,
}

/// Derive the allow-list from the environment handed to the run.
///
/// - `SSH_AUTH_SOCK`: the forwarded agent the run legitimately needs.
/// - `DOCKER_HOST` / `CONTAINER_HOST` with a `unix://` value: only when
///   the run explicitly named that socket. A daemon socket reached by
///   default is never allowed, because a container runtime would put
///   workload processes outside the Landlock domain.
/// - The kache daemon socket (`$XDG_CACHE_HOME/kache/ipc/d.sock`, or
///   `~/.cache/kache/ipc/d.sock`): the compiler-cache daemon builds talk
///   to when one is already running.
///
/// An abstract-form value (`@name`) names no pathname to allow, and it
/// turns abstract scoping off, because the scoped-out socket is the one
/// the run was handed. Relative and non-unix values name nothing to allow.
pub(super) fn policy(env: &BTreeMap<String, String>) -> LandlockPolicy {
    let mut sockets: Vec<PathBuf> = Vec::new();
    let mut scope_abstract = true;
    let allow = |path: &str, sockets: &mut Vec<PathBuf>| {
        let path = PathBuf::from(path);
        if !sockets.contains(&path) {
            sockets.push(path);
        }
    };
    if let Some(socket) = env.get("SSH_AUTH_SOCK") {
        if let Some(path) = pathname_socket(socket) {
            allow(path, &mut sockets);
        } else if is_abstract(socket) {
            scope_abstract = false;
        }
    }
    for key in ["DOCKER_HOST", "CONTAINER_HOST"] {
        let Some(value) = env.get(key) else { continue };
        let Some(rest) = value.strip_prefix("unix://") else {
            continue;
        };
        if let Some(path) = pathname_socket(rest) {
            allow(path, &mut sockets);
        } else if is_abstract(rest) {
            scope_abstract = false;
        }
    }
    if let Some(cache) = env
        .get("XDG_CACHE_HOME")
        .filter(|value| value.starts_with('/'))
        .map(PathBuf::from)
        .or_else(|| {
            env.get("HOME")
                .filter(|value| value.starts_with('/'))
                .map(|home| PathBuf::from(home).join(".cache"))
        })
    {
        let socket = cache.join("kache/ipc/d.sock");
        if !sockets.contains(&socket) {
            sockets.push(socket);
        }
    }
    LandlockPolicy {
        sockets,
        scope_abstract,
    }
}

/// The pathname form of a socket value: absolute, and not abstract.
fn pathname_socket(value: &str) -> Option<&str> {
    (value.starts_with('/') && !value.starts_with("/@")).then_some(value)
}

fn is_abstract(value: &str) -> bool {
    value.starts_with('@') || value.starts_with("/@")
}

/// The running kernel's Landlock ABI version, or -1 when Landlock is
/// unavailable (no such kernel support, or not Linux).
pub(super) fn abi_version() -> i32 {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: NULL attr with the VERSION flag (1) only reads the version.
        let version = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<libc::c_void>(),
                0usize,
                1,
            )
        };
        i32::try_from(version).unwrap_or(-1)
    }
    #[cfg(not(target_os = "linux"))]
    {
        -1
    }
}

/// Refuse native runs below Landlock ABI 9, where `RESOLVE_UNIX` does not
/// exist. The kernel is the same inside the unit, so checking here in the
/// daemon is checking the child's kernel too.
pub(super) fn probe_abi() -> Result<(), String> {
    match abi_version() {
        9.. => Ok(()),
        abi @ 0.. => Err(format!(
            "Landlock ABI {abi} is below 9, which native-run socket isolation requires; native runs are refused"
        )),
        _ => Err(
            "Landlock is unavailable on this kernel, which native-run socket isolation requires; native runs are refused"
                .to_string(),
        ),
    }
}

/// Restrict the calling (child) process with the ruleset the static
/// helper applies. Runs in the `pre_exec` child of the libc fallback
/// helper, after fork and before exec; a failure aborts the spawn, so the
/// workload never runs unrestricted. A listed socket that does not exist
/// gets no rule (a connect to it would fail anyway); every other failure
/// is an error.
#[cfg(target_os = "linux")]
pub(super) fn apply(sockets: &[PathBuf], scope_abstract: bool) -> io::Result<()> {
    // Bit values from the kernel's `include/uapi/linux/landlock.h`; the
    // libc crate carries the syscall numbers but not these constants.
    const FS_REFER: u64 = 1 << 13;
    const FS_RESOLVE_UNIX: u64 = 1 << 16;
    const RULE_PATH_BENEATH: i32 = 1;
    const SCOPE_ABSTRACT: u32 = 1;
    const SCOPE_SIGNAL: u32 = 1 << 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u32,
    }
    #[repr(C)]
    struct PathBeneath {
        allowed_access: u64,
        parent_fd: i32,
    }

    fn syscall_err() -> io::Error {
        io::Error::last_os_error()
    }
    fn add_rule(ruleset_fd: i32, access: u64, path: &std::path::Path) -> io::Result<()> {
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket path has a NUL"))?;
        // SAFETY: `c_path` is NUL-terminated and outlives the calls.
        let parent_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if parent_fd < 0 {
            return Err(syscall_err());
        }
        let rule = PathBeneath {
            allowed_access: access,
            parent_fd,
        };
        // SAFETY: `rule` matches the kernel's path-beneath layout and
        // outlives the call; flags 0.
        let added = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset_fd,
                RULE_PATH_BENEATH,
                &rule as *const PathBeneath,
                0usize,
            )
        };
        // SAFETY: `parent_fd` is our own descriptor, closed once.
        unsafe { libc::close(parent_fd) };
        if added < 0 {
            return Err(syscall_err());
        }
        Ok(())
    }

    let attr = RulesetAttr {
        handled_access_fs: FS_REFER | FS_RESOLVE_UNIX,
        handled_access_net: 0,
        scoped: SCOPE_SIGNAL | if scope_abstract { SCOPE_ABSTRACT } else { 0 },
    };
    // SAFETY: `attr` matches the kernel layout up to `scoped`; size 20 is
    // offsetof(scoped)+4, the ABI 6..=9 form, zero-filled beyond by the
    // kernel on newer ABIs.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            20usize,
            0usize,
        )
    };
    if fd < 0 {
        return Err(syscall_err());
    }
    let fd = fd as i32;
    let result = (|| {
        add_rule(fd, FS_REFER, std::path::Path::new("/"))?;
        for socket in sockets {
            match add_rule(fd, FS_RESOLVE_UNIX, socket) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        // SAFETY: prctl with a fixed option and argument.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
            return Err(syscall_err());
        }
        // SAFETY: `fd` is our ruleset descriptor; flags 0.
        let restricted = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, fd, 0usize) };
        if restricted < 0 {
            return Err(syscall_err());
        }
        Ok(())
    })();
    // SAFETY: `fd` is our own descriptor, closed once.
    unsafe { libc::close(fd) };
    result
}

#[cfg(not(target_os = "linux"))]
pub(super) fn apply(_sockets: &[PathBuf], _scope_abstract: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn allows_only_named_pathname_sockets() {
        let computed = policy(&env(&[
            ("SSH_AUTH_SOCK", "/run/user/1000/gcr/ssh"),
            ("DOCKER_HOST", "unix:///run/user/1000/podman/podman.sock"),
            ("CONTAINER_HOST", "tcp://localhost:2375"),
            ("HOME", "/home/tester"),
        ]));
        assert_eq!(
            computed.sockets,
            vec![
                PathBuf::from("/run/user/1000/gcr/ssh"),
                PathBuf::from("/run/user/1000/podman/podman.sock"),
                PathBuf::from("/home/tester/.cache/kache/ipc/d.sock"),
            ]
        );
        assert!(computed.scope_abstract);
    }

    #[test]
    fn abstract_agent_skips_scoping_and_relative_paths_name_nothing() {
        let computed = policy(&env(&[
            ("SSH_AUTH_SOCK", "@gcr/ssh"),
            ("DOCKER_HOST", "unix://relative.sock"),
        ]));
        assert!(computed.sockets.is_empty());
        assert!(!computed.scope_abstract);
    }

    #[test]
    fn kache_socket_follows_xdg_cache_home_and_needs_a_home() {
        let computed = policy(&env(&[
            ("XDG_CACHE_HOME", "/var/cache/x"),
            ("HOME", "/home/tester"),
        ]));
        assert_eq!(
            computed.sockets,
            vec![PathBuf::from("/var/cache/x/kache/ipc/d.sock")]
        );
        assert!(policy(&env(&[])).sockets.is_empty());
        assert!(policy(&env(&[("HOME", "relative")])).sockets.is_empty());
    }

    #[test]
    fn duplicate_sockets_are_listed_once() {
        let computed = policy(&env(&[
            ("SSH_AUTH_SOCK", "/run/agent.sock"),
            ("DOCKER_HOST", "unix:///run/agent.sock"),
        ]));
        assert_eq!(computed.sockets, vec![PathBuf::from("/run/agent.sock")]);
    }

    #[test]
    fn abi_probe_agrees_with_the_reported_version() {
        let abi = abi_version();
        match probe_abi() {
            Ok(()) => assert!(abi >= 9, "ABI {abi}"),
            Err(reason) => {
                assert!(abi < 9, "ABI {abi}");
                assert!(reason.contains("native runs are refused"), "{reason}");
            }
        }
    }
}
