//! Landlock layer for native runs under `runs.isolation: "unit"`.
//!
//! The transient unit hides barged's paths with mounts, but a run could
//! still signal barged and connect to pathname sockets that no hide covers.
//! The exec helper inside the unit therefore restricts the workload child
//! before exec with an in-process Landlock ruleset:
//!
//! - `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` (ABI 9) is handled, with an allow
//!   rule only for each socket the run legitimately needs
//!   ([`policy_from_trusted`]). Connects to sockets created outside the
//!   run's domain are denied (`EACCES`); sockets the run creates itself
//!   stay reachable.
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
use std::path::{Path, PathBuf};

/// The socket allow-list and scoping choices for one native run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LandlockPolicy {
    /// Pathname unix sockets the workload may connect to. Every entry
    /// existed as a socket file when the policy was derived.
    pub sockets: Vec<PathBuf>,
    /// Whether to scope abstract unix sockets to the run's domain.
    pub scope_abstract: bool,
}

impl LandlockPolicy {
    /// No socket grants, with abstract scoping on. For tests that launch
    /// units without a trusted environment.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self {
            sockets: Vec::new(),
            scope_abstract: true,
        }
    }
}

/// Derive the allow-list from *trusted* settings only: the daemon's
/// forwarded login snapshot merged under the operator's `runs.env`.
/// The run request's own environment is never consulted, so a caller
/// cannot widen its run's grants (naming `/`, the bus, or barged's
/// control socket gains nothing).
///
/// - `SSH_AUTH_SOCK`: the forwarded agent the run legitimately needs.
/// - `DOCKER_HOST` / `CONTAINER_HOST` with a `unix://` value: a daemon
///   socket the operator handed the run. A daemon socket reached only
///   at its default path is never allowed, because a container runtime
///   would put workload processes outside the Landlock domain.
/// - The kache daemon socket (`$XDG_CACHE_HOME/kache/ipc/d.sock` from
///   the trusted settings, else `<host_home>/.cache/kache/ipc/d.sock`):
///   the compiler-cache daemon builds talk to when one is running.
///
/// A candidate is granted only when it currently exists as a socket
/// file, so directories (`unix:///`) and regular files are rejected. An
/// abstract-form trusted value (`@name`) names no pathname to allow and
/// turns abstract scoping off, because the scoped-out socket is the one
/// the operator handed the run. Relative and non-unix values name
/// nothing to allow.
pub(super) fn policy_from_trusted(
    trusted: &BTreeMap<String, String>,
    host_home: &Path,
) -> LandlockPolicy {
    let mut sockets: Vec<PathBuf> = Vec::new();
    let mut scope_abstract = true;
    let allow = |path: &Path, sockets: &mut Vec<PathBuf>| {
        if is_socket_file(path) && !sockets.iter().any(|socket| socket == path) {
            sockets.push(path.to_path_buf());
        }
    };
    if let Some(socket) = trusted.get("SSH_AUTH_SOCK") {
        if let Some(path) = pathname_socket(socket) {
            allow(Path::new(path), &mut sockets);
        } else if is_abstract(socket) {
            scope_abstract = false;
        }
    }
    for key in ["DOCKER_HOST", "CONTAINER_HOST"] {
        let Some(value) = trusted.get(key) else {
            continue;
        };
        let Some(rest) = value.strip_prefix("unix://") else {
            continue;
        };
        if let Some(path) = pathname_socket(rest) {
            allow(Path::new(path), &mut sockets);
        } else if is_abstract(rest) {
            scope_abstract = false;
        }
    }
    let kache = trusted
        .get("XDG_CACHE_HOME")
        .filter(|value| value.starts_with('/'))
        .map(|value| Path::new(value).join("kache/ipc/d.sock"))
        .unwrap_or_else(|| host_home.join(".cache/kache/ipc/d.sock"));
    allow(&kache, &mut sockets);
    LandlockPolicy {
        sockets,
        scope_abstract,
    }
}

/// Whether `path` currently names a socket file (following links).
fn is_socket_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path)
            .map(|meta| meta.file_type().is_socket())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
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

/// Whether this kernel can apply the layer (ABI 9 or newer). For tests
/// that execute real helpers: below it they must expect refusal, not a
/// normal run.
#[cfg(test)]
#[allow(dead_code)]
pub(super) fn supported() -> bool {
    abi_version() >= 9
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

    /// Bind a listener at `path` (parents created) and return its path.
    /// The listener is leaked into the temp dir, which removes itself.
    fn bound_socket(short: &barge::testing::ShortAlias, rel: &str) -> PathBuf {
        // Through the short alias: deep temp paths exceed sun_path limits.
        let path = short.child(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("parent dir");
        let _listener = std::os::unix::net::UnixListener::bind(&path).expect("bind socket");
        std::mem::forget(_listener);
        path
    }

    #[test]
    fn allows_only_existing_trusted_pathname_sockets() {
        let temp = barge::testing::TempDir::new("landlock-policy").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let agent = bound_socket(&short, "agent.sock");
        let podman = bound_socket(&short, "podman.sock");
        let kache = bound_socket(&short, "home/.cache/kache/ipc/d.sock");
        let computed = policy_from_trusted(
            &env(&[
                ("SSH_AUTH_SOCK", agent.to_str().expect("agent path")),
                ("DOCKER_HOST", &format!("unix://{}", podman.display())),
                ("CONTAINER_HOST", "tcp://localhost:2375"),
            ]),
            &short.child("home"),
        );
        assert_eq!(computed.sockets, vec![agent, podman, kache]);
        assert!(computed.scope_abstract);
    }

    #[test]
    fn hostile_trusted_values_name_no_grants() {
        let temp = barge::testing::TempDir::new("landlock-hostile").expect("temp dir");
        let regular = temp.child("regular-file");
        std::fs::write(&regular, b"x").expect("regular file");
        let dir = temp.child("a-directory");
        std::fs::create_dir(&dir).expect("dir");
        // A directory grant (`unix:///`) would allow every socket beneath
        // it; non-sockets and missing paths are never granted.
        let computed = policy_from_trusted(
            &env(&[
                ("DOCKER_HOST", "unix:///"),
                ("CONTAINER_HOST", &format!("unix://{}", regular.display())),
                ("SSH_AUTH_SOCK", dir.to_str().expect("dir path")),
                ("XDG_CACHE_HOME", "/nonexistent-landlock-fixture"),
            ]),
            &temp.child("home"),
        );
        assert!(computed.sockets.is_empty(), "{computed:?}");
        assert!(computed.scope_abstract);
    }

    #[test]
    fn abstract_agent_skips_scoping_and_relative_paths_name_nothing() {
        let temp = barge::testing::TempDir::new("landlock-abstract").expect("temp dir");
        let computed = policy_from_trusted(
            &env(&[
                ("SSH_AUTH_SOCK", "@gcr/ssh"),
                ("DOCKER_HOST", "unix://relative.sock"),
            ]),
            &temp.child("home"),
        );
        assert!(computed.sockets.is_empty());
        assert!(!computed.scope_abstract);
    }

    #[test]
    fn kache_socket_follows_trusted_xdg_cache_home() {
        let temp = barge::testing::TempDir::new("landlock-kache").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let socket = bound_socket(&short, "cache/kache/ipc/d.sock");
        let cache_home = socket
            .parent()
            .expect("ipc")
            .parent()
            .expect("kache")
            .parent()
            .expect("cache")
            .to_path_buf();
        let computed = policy_from_trusted(
            &env(&[("XDG_CACHE_HOME", cache_home.to_str().expect("cache path"))]),
            &short.child("home"),
        );
        assert_eq!(computed.sockets, vec![socket]);
    }

    #[test]
    fn duplicate_sockets_are_listed_once() {
        let temp = barge::testing::TempDir::new("landlock-dup").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let agent = bound_socket(&short, "agent.sock");
        let computed = policy_from_trusted(
            &env(&[
                ("SSH_AUTH_SOCK", agent.to_str().expect("agent path")),
                ("DOCKER_HOST", &format!("unix://{}", agent.display())),
            ]),
            &short.child("home"),
        );
        assert_eq!(computed.sockets, vec![agent]);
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
