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

/// One granted socket, pinned to the identity verified when the
/// policy was derived. The helpers recheck this identity on the
/// descriptor they open (`O_NOFOLLOW` + `fstat`), so a path replaced
/// or redirected after derivation gets no grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantedSocket {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub uid: u32,
}

/// The socket allow-list and scoping choices for one native run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LandlockPolicy {
    /// Pathname unix sockets the workload may connect to, each pinned
    /// to its verified device/inode/owner identity.
    pub sockets: Vec<GrantedSocket>,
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

    /// Pin and allow one daemon-owned Unix socket (such as a phase's own
    /// credential socket). Fails closed if the path is not an unlinked-safe
    /// single-link socket file.
    pub(super) fn allow_socket(&mut self, path: &Path) -> Result<(), String> {
        let Some(pinned) = pin_socket(path) else {
            return Err(format!(
                "cannot pin credential socket {} for native unit isolation",
                path.display()
            ));
        };
        if !self.sockets.iter().any(|socket| socket.path == pinned.path) {
            self.sockets.push(pinned);
        }
        Ok(())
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
///
/// A candidate is granted only when it currently exists as a socket
/// file that is not a symlink, so directories (`unix:///`) and regular
/// files are rejected, and the grant pins the socket's
/// device/inode/owner identity for the helper to recheck on its opened
/// descriptor. An abstract-form trusted value (`@name`) names no
/// pathname to allow and turns abstract scoping off, because the
/// scoped-out socket is the one the operator handed the run. Relative
/// and non-unix values name nothing to allow.
pub(super) fn policy_from_trusted(trusted: &BTreeMap<String, String>) -> LandlockPolicy {
    let mut sockets: Vec<GrantedSocket> = Vec::new();
    let mut scope_abstract = true;
    let allow = |path: &Path, sockets: &mut Vec<GrantedSocket>| {
        if let Some(pinned) = pin_socket(path) {
            if !sockets.iter().any(|socket| socket.path == pinned.path) {
                sockets.push(pinned);
            }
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
    // No automatic kache grant: the daemon socket lives at a derived
    // path in a cache directory a workload routinely writes, so
    // whatever socket exists there at derivation time cannot be
    // established as the kache daemon's (a prior run could hard-link
    // an unrelated socket into place). Builds use kache daemonless or
    // with an in-run daemon instead.
    LandlockPolicy {
        sockets,
        scope_abstract,
    }
}

/// Pin `path` when it currently names a socket file without following
/// a final symlink, and only when that socket has exactly one link:
/// `symlink_metadata` reports a symlink itself (never a socket), so a
/// redirected trusted path is rejected here, and a hard-linked alias
/// of an unrelated socket (same device/inode/owner, extra link) is
/// rejected by the link count. Intermediate components are followed
/// to the examined inode, which is then pinned: the helper rechecks
/// that identity on its descriptor, so a later redirection or
/// replacement changes the inode and loses the grant, while a
/// pre-planted alias would need a second link (rejected) or write
/// access to the victim socket's own directory.
fn pin_socket(path: &Path) -> Option<GrantedSocket> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let meta = std::fs::symlink_metadata(path).ok()?;
        if !meta.file_type().is_socket() || meta.nlink() != 1 {
            return None;
        }
        Some(GrantedSocket {
            path: path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
            uid: meta.uid(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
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
/// workload never runs unrestricted. Each granted socket is opened
/// `O_NOFOLLOW` and identity-checked (`fstat`: socket type plus the
/// pinned device/inode/owner) on that very descriptor before its rule
/// is added; a socket that vanished, was replaced, or is a symlink
/// gets no rule (connects to it then fail closed), never a rule for
/// whatever the path now names.
#[cfg(target_os = "linux")]
pub(super) fn apply(sockets: &[GrantedSocket], scope_abstract: bool) -> io::Result<()> {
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
    fn add_rule_fd(ruleset_fd: i32, access: u64, parent_fd: i32) -> io::Result<()> {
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
        if added < 0 {
            return Err(syscall_err());
        }
        Ok(())
    }
    fn add_rule(ruleset_fd: i32, access: u64, path: &std::path::Path) -> io::Result<()> {
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has a NUL"))?;
        // SAFETY: `c_path` is NUL-terminated and outlives the calls.
        let parent_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if parent_fd < 0 {
            return Err(syscall_err());
        }
        let added = add_rule_fd(ruleset_fd, access, parent_fd);
        // SAFETY: `parent_fd` is our own descriptor, closed once.
        unsafe { libc::close(parent_fd) };
        added
    }
    /// Open one granted socket without following a final symlink and
    /// verify the descriptor still names the pinned socket. `None`
    /// (no grant) when the path vanished, is a symlink, is not a
    /// socket, or its identity differs from the pin.
    fn open_pinned(socket: &GrantedSocket) -> io::Result<Option<i32>> {
        let c_path = std::ffi::CString::new(socket.path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket path has a NUL"))?;
        // SAFETY: `c_path` is NUL-terminated and outlives the calls.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return Ok(None);
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is ours and `stat` points to valid, writable
        // storage for the duration of the call.
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
            // SAFETY: `fd` is our own descriptor, closed once.
            unsafe { libc::close(fd) };
            return Ok(None);
        }
        // SAFETY: fstat succeeded, so the struct is initialized.
        let stat = unsafe { stat.assume_init() };
        if (stat.st_mode & libc::S_IFMT) != libc::S_IFSOCK
            || stat.st_dev != socket.dev
            || stat.st_ino != socket.ino
            || stat.st_uid != socket.uid
        {
            // SAFETY: `fd` is our own descriptor, closed once.
            unsafe { libc::close(fd) };
            return Ok(None);
        }
        Ok(Some(fd))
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
            if let Some(parent_fd) = open_pinned(socket)? {
                let added = add_rule_fd(fd, FS_RESOLVE_UNIX, parent_fd);
                // SAFETY: `parent_fd` is our own descriptor, closed once.
                unsafe { libc::close(parent_fd) };
                added?;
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
pub(super) fn apply(_sockets: &[GrantedSocket], _scope_abstract: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(policy: &LandlockPolicy) -> Vec<PathBuf> {
        policy
            .sockets
            .iter()
            .map(|socket| socket.path.clone())
            .collect()
    }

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
        // Even a genuine socket at the derived kache path is not
        // granted: there is no automatic kache grant.
        let _kache = bound_socket(&short, "home/.cache/kache/ipc/d.sock");
        let computed = policy_from_trusted(&env(&[
            ("SSH_AUTH_SOCK", agent.to_str().expect("agent path")),
            ("DOCKER_HOST", &format!("unix://{}", podman.display())),
            ("CONTAINER_HOST", "tcp://localhost:2375"),
        ]));
        assert_eq!(paths(&computed), vec![agent, podman]);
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
        let computed = policy_from_trusted(&env(&[
            ("DOCKER_HOST", "unix:///"),
            ("CONTAINER_HOST", &format!("unix://{}", regular.display())),
            ("SSH_AUTH_SOCK", dir.to_str().expect("dir path")),
            ("XDG_CACHE_HOME", "/nonexistent-landlock-fixture"),
        ]));
        assert!(computed.sockets.is_empty(), "{computed:?}");
        assert!(computed.scope_abstract);
    }

    #[test]
    fn abstract_agent_skips_scoping_and_relative_paths_name_nothing() {
        let computed = policy_from_trusted(&env(&[
            ("SSH_AUTH_SOCK", "@gcr/ssh"),
            ("DOCKER_HOST", "unix://relative.sock"),
        ]));
        assert!(computed.sockets.is_empty());
        assert!(!computed.scope_abstract);
    }

    #[test]
    fn kache_path_is_never_automatically_granted() {
        let temp = barge::testing::TempDir::new("landlock-kache").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let socket = bound_socket(&short, "cache/kache/ipc/d.sock");
        let home_socket = bound_socket(&short, "home/.cache/kache/ipc/d.sock");
        let cache_home = socket
            .parent()
            .expect("ipc")
            .parent()
            .expect("kache")
            .parent()
            .expect("cache")
            .to_path_buf();
        // Neither a trusted XDG_CACHE_HOME nor the home fallback grants
        // the derived kache path, whatever socket sits there.
        let computed = policy_from_trusted(&env(&[(
            "XDG_CACHE_HOME",
            cache_home.to_str().expect("cache path"),
        )]));
        assert!(
            computed.sockets.is_empty(),
            "no automatic kache grant: {computed:?}"
        );
        drop(home_socket);
    }

    #[test]
    fn hardlinked_alias_is_never_granted() {
        let temp = barge::testing::TempDir::new("landlock-hardlink").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let victim = bound_socket(&short, "victim.sock");
        let alias = short.child("agent.sock");
        // A prior run could hard-link an unrelated same-owner socket
        // into a trusted path: same device/inode/owner, but two links.
        std::fs::hard_link(&victim, &alias).expect("hard link");
        let computed = policy_from_trusted(&env(&[(
            "SSH_AUTH_SOCK",
            alias.to_str().expect("alias path"),
        )]));
        assert!(
            computed.sockets.is_empty(),
            "hard-linked alias must not be granted: {computed:?}"
        );
        // With the alias gone the socket itself (one link) pins again.
        std::fs::remove_file(&alias).expect("remove alias");
        let computed = policy_from_trusted(&env(&[(
            "SSH_AUTH_SOCK",
            victim.to_str().expect("victim path"),
        )]));
        assert_eq!(paths(&computed), vec![victim]);
    }

    #[test]
    fn duplicate_sockets_are_listed_once() {
        let temp = barge::testing::TempDir::new("landlock-dup").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let agent = bound_socket(&short, "agent.sock");
        let computed = policy_from_trusted(&env(&[
            ("SSH_AUTH_SOCK", agent.to_str().expect("agent path")),
            ("DOCKER_HOST", &format!("unix://{}", agent.display())),
        ]));
        assert_eq!(paths(&computed), vec![agent]);
    }

    #[test]
    fn symlinked_trusted_paths_are_never_granted() {
        let temp = barge::testing::TempDir::new("landlock-symlink").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let victim = bound_socket(&short, "victim.sock");
        let link = short.child("agent-link.sock");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink to socket");
        let dir = short.child("socket-dir");
        std::fs::create_dir(&dir).expect("dir");
        let dir_link = short.child("docker-link");
        std::os::unix::fs::symlink(&dir, &dir_link).expect("symlink to dir");
        // A symlink at a trusted path (even to a real socket) is not
        // granted: following it would pin whatever it points at today,
        // and a later swap could redirect the grant.
        let computed = policy_from_trusted(&env(&[
            ("SSH_AUTH_SOCK", link.to_str().expect("link path")),
            ("DOCKER_HOST", &format!("unix://{}", dir_link.display())),
        ]));
        assert!(computed.sockets.is_empty(), "{computed:?}");
        assert!(computed.scope_abstract);
    }

    /// Adversarial apply: a grant pinned to one socket inode must not
    /// transfer to a replacement socket at the same path, nor through
    /// a symlink at the granted path. Runs the apply+connect in a
    /// freshly exec'd copy of this test binary (env-selected), so the
    /// restriction never touches the harness process.
    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_socket_apply_rejects_replacement_and_symlink() {
        use std::os::unix::net::{UnixListener, UnixStream};
        let probe = |name: &str| std::env::var(name).ok();
        if let (Some(path), Some(ino), Some(dev), Some(uid), Some(connect)) = (
            probe("BARGE_LANDLOCK_PIN_PATH"),
            probe("BARGE_LANDLOCK_PIN_INO"),
            probe("BARGE_LANDLOCK_PIN_DEV"),
            probe("BARGE_LANDLOCK_PIN_UID"),
            probe("BARGE_LANDLOCK_PIN_CONNECT"),
        ) {
            let granted = GrantedSocket {
                path: PathBuf::from(&path),
                ino: ino.parse().expect("ino"),
                dev: dev.parse().expect("dev"),
                uid: uid.parse().expect("uid"),
            };
            apply(&[granted], true).expect("apply pinned socket");
            let code = match UnixStream::connect(&connect) {
                Ok(_) => 0,
                Err(error) if error.raw_os_error() == Some(libc::EACCES) => 1,
                Err(_) => 2,
            };
            std::process::exit(code);
        }
        if !supported() {
            eprintln!("skipped: this kernel has no Landlock ABI 9");
            return;
        }
        let temp = barge::testing::TempDir::new("landlock-pin").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let socket_a = bound_socket(&short, "a.sock");
        let pin_a = policy_from_trusted(&env(&[(
            "SSH_AUTH_SOCK",
            socket_a.to_str().expect("a path"),
        )]))
        .sockets
        .into_iter()
        .next()
        .expect("pinned a");
        let run_child = |path: &Path, pin: &GrantedSocket, connect: &Path| -> i32 {
            let output = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "runs::landlock::tests::pinned_socket_apply_rejects_replacement_and_symlink",
                    "--exact",
                    "--nocapture",
                ])
                .env("BARGE_LANDLOCK_PIN_PATH", path)
                .env("BARGE_LANDLOCK_PIN_INO", pin.ino.to_string())
                .env("BARGE_LANDLOCK_PIN_DEV", pin.dev.to_string())
                .env("BARGE_LANDLOCK_PIN_UID", pin.uid.to_string())
                .env("BARGE_LANDLOCK_PIN_CONNECT", connect)
                .output()
                .expect("probe child");
            output.status.code().expect("probe exit code")
        };
        // Positive control: the pinned socket itself connects.
        assert_eq!(run_child(&socket_a, &pin_a, &socket_a), 0, "pinned socket");
        // Replacement: a different socket bound at the same path after
        // pinning gets no grant from the old pin.
        std::fs::remove_file(&socket_a).expect("unlink a path");
        let _socket_b = UnixListener::bind(&socket_a).expect("replacement socket");
        assert_eq!(
            run_child(&socket_a, &pin_a, &socket_a),
            1,
            "replacement socket at the pinned path must be denied"
        );
        // Symlink: a pin naming the victim's identity but reached
        // through a symlink grants nothing (O_NOFOLLOW).
        let victim = bound_socket(&short, "victim.sock");
        let victim_meta = std::fs::metadata(&victim).expect("victim metadata");
        let link = short.child("link.sock");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        let link_pin = {
            use std::os::unix::fs::MetadataExt;
            GrantedSocket {
                path: link.clone(),
                ino: victim_meta.ino(),
                dev: victim_meta.dev(),
                uid: victim_meta.uid(),
            }
        };
        assert_eq!(
            run_child(&link, &link_pin, &link),
            1,
            "symlinked path must be denied"
        );
    }

    #[test]
    fn allow_socket_pins_single_link_socket_and_rejects_symlinks_hardlinks_and_files() {
        let temp = barge::testing::TempDir::new("landlock-allow-socket").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let sock = bound_socket(&short, "cred.sock");
        let mut policy = LandlockPolicy::empty();
        policy.allow_socket(&sock).expect("pin real socket");
        policy
            .allow_socket(&sock)
            .expect("duplicate pin is idempotent");
        assert_eq!(paths(&policy), vec![sock.clone()]);

        let link = short.child("cred-link.sock");
        std::os::unix::fs::symlink(&sock, &link).expect("symlink");
        assert!(policy.allow_socket(&link).is_err(), "symlink must fail");

        let regular = short.child("regular.txt");
        std::fs::write(&regular, b"x").expect("regular file");
        assert!(
            policy.allow_socket(&regular).is_err(),
            "regular file must fail"
        );

        let hardlink = short.child("cred-hardlink.sock");
        std::fs::hard_link(&sock, &hardlink).expect("hard link");
        assert!(
            policy.allow_socket(&hardlink).is_err(),
            "hard-linked socket must fail"
        );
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
