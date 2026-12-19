//! Process-group command execution, strict environment construction,
//! budgeted toolchain verification, budget enforcement and cancellation.
//!
//! Tom's limits (docs/knowledge/machines.md):
//! - Command is argv only, with no shell.
//! - Environment comes from the configured run mode, request, operator
//!   config and executor-managed places.
//! - Runs as `barged`'s own unprivileged user in its own process group.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{RunOutcome, RunStage, RunVersion};
use barge_containers::{BindMount, ContainerSpec, Engine, Network, Podman, Running};
use barge_machine::{RunImage, RunOutputStream};

use crate::runs::places::{RunPlaces, PLACE_VARS};
use crate::runs::private::PrivatePaths;
use crate::runs::transient;
use crate::runs::RunBudget;
use crate::{Error, Result};

mod command;

pub(crate) use command::run_command;
pub(super) use command::run_command_with_redaction;

/// Internal subcommand used inside Podman containers (`/.barge-exec __exec-wait`)
/// so `barged` captures the child's exact `waitpid` exit-vs-signal status
/// without requiring Python, `/bin/sh`, or any other interpreter in the image.
pub const EXEC_WAIT_SUBCOMMAND: &str = "__exec-wait";

/// Read-only mount path of the static container exec helper inside each run container.
const CONTAINER_EXEC_HELPER_PATH: &str = "/.barge-exec";

/// Single-file bind-mount path of the exit-status channel inside each run container.
const CONTAINER_STATUS_PATH: &str = "/.barge-status";

/// On Linux (`x86_64` / `aarch64`), `build.rs` compiles `exec_helper_linux.rs`
/// into a static, zero-libc ELF binary so containers work even in shell-less or
/// `FROM scratch` images without glibc or Python.
#[cfg(has_static_exec_helper)]
const STATIC_EXEC_HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/barged-exec-static"));

/// PID of the child currently supervised by `run_exec_wait_cli`, for signal forwarding.
static EXEC_WAIT_CHILD_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_exec_wait_signal(sig: libc::c_int) {
    let pgid = EXEC_WAIT_CHILD_PID.load(Ordering::SeqCst);
    if pgid > 0 {
        // SAFETY: `libc::kill` is async-signal-safe per POSIX.1-2008 and `pgid`
        // is our own live child's process group recorded before `wait()`.
        unsafe {
            if libc::kill(-pgid, sig) != 0 {
                libc::kill(pgid, sig);
            }
        }
    }
}

/// Execute `<status-path> [--landlock [--landlock-abstract]
/// [--landlock-sock=<path>]...] [--read-env] -- <program> [args...]`
/// directly and write the child's exact exit code or signal into the
/// status file. The Landlock tokens appear only on the native-unit path;
/// the child then runs restricted by `runs::landlock`.
pub fn run_exec_wait_cli(arguments: &[String]) -> ExitCode {
    let Some((status_path, rest)) = arguments.split_first() else {
        return ExitCode::from(127);
    };
    let mut landlock = false;
    let mut landlock_abstract = false;
    let mut landlock_sockets: Vec<super::landlock::GrantedSocket> = Vec::new();
    let mut rest = rest;
    while let Some((flag, tail)) = rest.split_first() {
        if flag == "--landlock" {
            landlock = true;
        } else if flag == "--landlock-abstract" {
            landlock_abstract = true;
        } else if let Some(socket) = flag.strip_prefix("--landlock-sock=") {
            // `--landlock-sock=<ino>:<dev>:<uid>:<path>`; a malformed
            // token grants nothing rather than guessing at a path.
            let mut fields = socket.splitn(4, ':');
            let parsed = (|| {
                Some(super::landlock::GrantedSocket {
                    ino: fields.next()?.parse().ok()?,
                    dev: fields.next()?.parse().ok()?,
                    uid: fields.next()?.parse().ok()?,
                    path: PathBuf::from(fields.next()?),
                })
            })();
            if let Some(pinned) = parsed {
                if !pinned.path.as_os_str().is_empty() {
                    landlock_sockets.push(pinned);
                }
            }
        } else {
            break;
        }
        rest = tail;
    }
    let (read_env, rest) = match rest.split_first() {
        Some((flag, rest)) if flag == "--read-env" => (true, rest),
        _ => (false, rest),
    };
    let Some((sep, argv)) = rest.split_first() else {
        return ExitCode::from(127);
    };
    if sep != "--" {
        return ExitCode::from(127);
    }
    let Some((program, args)) = argv.split_first() else {
        return ExitCode::from(127);
    };

    // Open the status sidecar before spawning, so a command cannot disrupt
    // reporting by unlinking it. The child never inherits its descriptor.
    let mut status_file = File::create(status_path).ok();
    let mut cmd = Command::new(program);
    cmd.args(args);
    if read_env {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        let mut len = [0; 8];
        if input.read_exact(&mut len).is_err() {
            return ExitCode::from(127);
        }
        let Ok(len) = usize::try_from(u64::from_le_bytes(len)) else {
            return ExitCode::from(127);
        };
        let mut bytes = Vec::new();
        if input.take(len as u64).read_to_end(&mut bytes).is_err() || bytes.len() != len {
            return ExitCode::from(127);
        }
        let Some(bytes) = bytes.strip_suffix(&[0]) else {
            return ExitCode::from(127);
        };
        for entry in bytes.split(|byte| *byte == 0) {
            let Some(key_end) = entry.iter().position(|byte| *byte == b'=') else {
                return ExitCode::from(127);
            };
            cmd.env(
                OsStr::from_bytes(&entry[..key_end]),
                OsStr::from_bytes(&entry[key_end + 1..]),
            );
        }
        cmd.stdin(Stdio::null());
    }
    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and places
    // the command in its own process group so forwarded SIGTERM/SIGINT reaches
    // both the command and its descendants. The Landlock apply is the same
    // raw-syscall sequence the static helper runs in its child; this helper
    // process is single-threaded here, and an apply failure fails the spawn.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if landlock {
                super::landlock::apply(&landlock_sockets, landlock_abstract)?;
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(file) = status_file.as_mut() {
                let _ = writeln!(file, "spawn_error cannot spawn {program:?}: {error}");
                let _ = file.flush();
            }
            return ExitCode::from(127);
        }
    };

    // The workload leads its own process group, so this id is the group barged
    // inspects for a service's listeners. The exit report replaces this line.
    if let Some(file) = status_file.as_mut() {
        let _ = writeln!(file, "started {}", child.id());
        let _ = file.flush();
    }
    if let Ok(pid) = i32::try_from(child.id()) {
        EXEC_WAIT_CHILD_PID.store(pid, Ordering::SeqCst);
        // SAFETY: `forward_exec_wait_signal` only performs an atomic load and
        // an async-signal-safe `kill(2)` call.
        unsafe {
            libc::signal(
                libc::SIGTERM,
                forward_exec_wait_signal as *const () as libc::sighandler_t,
            );
            libc::signal(
                libc::SIGINT,
                forward_exec_wait_signal as *const () as libc::sighandler_t,
            );
        }
    }

    let status = child.wait();
    EXEC_WAIT_CHILD_PID.store(0, Ordering::SeqCst);

    match status {
        Ok(status) => {
            if let Some(code) = status.code() {
                if let Some(file) = status_file.as_mut() {
                    let _ = file.seek(SeekFrom::Start(0));
                    let _ = file.set_len(0);
                    let _ = writeln!(file, "exit {code}");
                    let _ = file.flush();
                }
                ExitCode::from(u8::try_from(code & 0xff).unwrap_or(1))
            } else if let Some(signal) = status.signal() {
                if let Some(file) = status_file.as_mut() {
                    let _ = file.seek(SeekFrom::Start(0));
                    let _ = file.set_len(0);
                    let _ = writeln!(file, "signal {signal}");
                    let _ = file.flush();
                }
                ExitCode::from(u8::try_from((128 + signal) & 0xff).unwrap_or(128))
            } else {
                ExitCode::from(1)
            }
        }
        Err(error) => {
            if let Some(file) = status_file.as_mut() {
                let _ = file.seek(SeekFrom::Start(0));
                let _ = file.set_len(0);
                let _ = writeln!(file, "spawn_error cannot wait on {program:?}: {error}");
                let _ = file.flush();
            }
            ExitCode::from(127)
        }
    }
}

/// Standard container PATH entries ensured inside the run image so image-level
/// tools (`cargo-nextest`, compilers, `pkg-config`, `node`) are always found.
const CONTAINER_STANDARD_PATHS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin"];

/// Dedicated directory inside `build_root` (separate from `tmp` / `TMPDIR`)
/// holding per-container exit-status sidecar files.
const CONTAINER_STATUS_DIR_NAME: &str = ".barge-status";

/// True when an entry name inside `~/.cargo` is a Cargo credential file that
/// must never be readable inside a container.
fn is_cargo_credential_entry(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    s == "credentials" || s == "credentials.toml" || s.starts_with("credentials.")
}

/// Which phase of a run a container belongs to, used to derive a unique
/// container name from the run ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContainerPhase {
    Toolchain,
    Prepare,
    Command,
}

/// Directory mounts selected by the request version.
#[derive(Debug, Clone, Copy)]
pub(super) enum ContainerStorage<'a> {
    Legacy(&'a Path),
    Generic(&'a RunPlaces, &'a [barge_machine::RunMount]),
}

/// Container execution settings for one `podman run` invocation.
#[derive(Debug, Clone)]
pub(crate) struct ContainerRun<'a> {
    pub(crate) image: &'a str,
    pub(crate) name: String,
    pub(crate) host_env: &'a HostEnv,
    pub(crate) build_root: &'a Path,
    pub(super) storage: ContainerStorage<'a>,
    pub(crate) offline: bool,
    pub(crate) mirror_dir: Option<&'a Path>,
    pub(crate) extra_mirror_dirs: &'a [PathBuf],
    #[cfg_attr(has_static_exec_helper, allow(dead_code))]
    pub(crate) exec_helper: &'a Path,
    /// Ephemeral host credential socket mounted only during phases with Git credentials.
    pub(crate) cred_socket: Option<&'a Path>,
    /// Run-private secrets directory mounted read-only only during phases with file secrets.
    pub(crate) secrets_dir: Option<&'a Path>,
    /// What none of this container's mounts may expose.
    pub(super) private: &'a PrivatePaths,
}

/// Where one native command runs under `runs.isolation: "unit"`.
#[derive(Debug, Clone)]
pub(crate) struct NativeUnit<'a> {
    pub(crate) host_env: &'a HostEnv,
    /// Transient unit name, `barge-run-` prefixed so startup finds leftovers.
    pub(crate) name: String,
    pub(crate) runtime_dir: &'a Path,
    pub(crate) registry_dir: &'a Path,
    pub(crate) private: &'a PrivatePaths,
    /// Additional barged-owned directories hidden from the native unit (such as
    /// `barged/logs`).
    pub(crate) extra_hidden: Vec<PathBuf>,
    /// Barged-owned directories mounted read-only inside the native unit (such
    /// as `barged/mirrors`).
    pub(crate) read_only_paths: Vec<PathBuf>,
    /// Where the exec helper and the status file are staged.
    pub(crate) build_root: &'a Path,
    pub(crate) exec_helper: &'a Path,
    /// Landlock grants derived from trusted settings and the phase's own
    /// credential socket (see `runs::landlock`); never from the run request's
    /// environment.
    pub(crate) landlock: super::landlock::LandlockPolicy,
}

/// Derive an unambiguous podman container name from a validated run ID and
/// phase. The phase prefix precedes the run ID so IDs ending in `-toolchain`
/// can never collide with another run's toolchain probe.
pub(crate) fn container_name(request_id: &str, phase: ContainerPhase) -> String {
    match phase {
        ContainerPhase::Command => format!("barge-run-cmd-{request_id}"),
        ContainerPhase::Prepare => format!("barge-run-prep-{request_id}"),
        ContainerPhase::Toolchain => format!("barge-run-tc-{request_id}"),
    }
}

/// Host Cargo lock files ensured and bind-mounted on top of the shared Barge
/// Cargo home so concurrent container slots AND host Cargo processes always
/// share the exact same lock inodes for the shared `registry` and `git` caches.
const CARGO_SHARED_CACHE_DIRS: [&str; 2] = ["registry", "git"];
const CARGO_SHARED_LOCK_FILES: &[&str] =
    &[".package-cache", ".package-cache-mutate", ".global-cache"];

/// Ensure `~/.cargo/registry`, `~/.cargo/git`, and Cargo's cache lock files
/// exist when `~/.cargo` exists on the host so concurrent container slots and
/// host Cargo always bind-mount and lock the same inodes.
pub(crate) fn ensure_cargo_cache_dirs(home: &Path) {
    let cargo_home = home.join(".cargo");
    if cargo_home.is_dir() {
        for sub in CARGO_SHARED_CACHE_DIRS {
            let _ = fs::create_dir_all(cargo_home.join(sub));
        }
        for lock_file in CARGO_SHARED_LOCK_FILES {
            let path = cargo_home.join(lock_file);
            if !path.is_dir() {
                let _ = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(&path);
            }
        }
    }
}

fn container_status_dir(build_root: &Path) -> PathBuf {
    build_root.join(CONTAINER_STATUS_DIR_NAME)
}

fn container_status_path(build_root: &Path, container_name: &str) -> PathBuf {
    container_status_dir(build_root).join(container_name)
}

/// Validate that `image` exists locally in podman and inspect its image ID.
pub(crate) fn validate_image(host: &HostEnv, field: &str, image: &str) -> Result<RunImage> {
    let engine = transient::engine(host);
    let exists = engine.image_exists(image).map_err(|error| {
        Error::new(format!(
            "{field} {image:?} is configured, but its local Podman image could not be checked: {error}"
        ))
    })?;
    if !exists {
        return Err(Error::new(format!(
            "configured {field} {image:?} is missing; build it with: podman build -t {image} packaging/barged/run-image"
        )));
    }

    let id = engine.image_id(image).ok();

    Ok(RunImage {
        reference: image.to_string(),
        id,
    })
}

fn container_path(base: &str) -> String {
    let mut entries: Vec<&str> = base.split(':').filter(|s| !s.is_empty()).collect();
    for standard in CONTAINER_STANDARD_PATHS {
        if !entries.contains(standard) {
            entries.push(standard);
        }
    }
    entries.join(":")
}

fn push_volume_mount(mounts: &mut Vec<BindMount>, path: &Path, read_only: bool) {
    mounts.push(BindMount {
        source: path.to_path_buf(),
        target: path.to_path_buf(),
        read_only,
    });
}

/// Materialize the embedded static Linux exec helper inside `build_root/.barge-status`
/// so containers never depend on host glibc or `/bin/sh`. On non-Linux hosts
/// (unit/integration tests), returns `container.exec_helper` directly.
pub(crate) fn prepare_exec_helper(container: &ContainerRun<'_>) -> Result<PathBuf> {
    materialize_exec_helper(container.build_root, container.exec_helper)
}

/// Stage the exec helper in `build_root`'s status directory, or return `fallback`
/// where no static helper is embedded.
pub(crate) fn materialize_exec_helper(build_root: &Path, fallback: &Path) -> Result<PathBuf> {
    #[cfg(has_static_exec_helper)]
    {
        use std::os::unix::fs::PermissionsExt;

        let _ = fallback;

        let dir = container_status_dir(build_root);
        fs::create_dir_all(&dir).map_err(|error| {
            Error::new(format!(
                "cannot create container status dir {}: {error}",
                dir.display()
            ))
        })?;
        let helper_path = dir.join("exec-helper");
        if fs::symlink_metadata(&helper_path).is_ok_and(|meta| meta.is_file())
            && fs::read(&helper_path).is_ok_and(|bytes| bytes == STATIC_EXEC_HELPER)
        {
            return Ok(helper_path);
        }
        let mut helper = tempfile::NamedTempFile::new_in(&dir).map_err(|error| {
            Error::new(format!(
                "cannot stage static exec helper in {}: {error}",
                dir.display()
            ))
        })?;
        helper
            .write_all(STATIC_EXEC_HELPER)
            .map_err(|error| Error::new(format!("cannot write static exec helper: {error}")))?;
        helper
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|error| Error::new(format!("cannot chmod static exec helper: {error}")))?;
        helper.persist(&helper_path).map_err(|error| {
            Error::new(format!(
                "cannot install static exec helper {}: {error}",
                helper_path.display()
            ))
        })?;
        Ok(helper_path)
    }
    #[cfg(not(has_static_exec_helper))]
    {
        let _ = build_root;
        Ok(fallback.to_path_buf())
    }
}

/// Resolve daemon policy into engine-neutral settings. Entries that cannot
/// round-trip through Podman's env file go through the exec helper instead.
#[allow(clippy::too_many_arguments)]
fn build_container_spec(
    container: &ContainerRun<'_>,
    exec_helper: &Path,
    status_path: &Path,
    checkout_dir: &Path,
    work_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<(ContainerSpec, BTreeMap<String, String>)> {
    let mut mounts = Vec::new();
    match container.storage {
        ContainerStorage::Legacy(_) => {
            push_volume_mount(&mut mounts, checkout_dir, false);
            push_volume_mount(&mut mounts, &container.build_root.join("target"), false);
            push_volume_mount(&mut mounts, &container.build_root.join("tmp"), false);
        }
        ContainerStorage::Generic(places, tool_mounts) => {
            for path in places.directories(checkout_dir) {
                push_volume_mount(&mut mounts, path, false);
            }
            for mount in tool_mounts {
                fs::metadata(&mount.path).map_err(|e| {
                    crate::Error::new(format!(
                        "runs.mounts path {} is unavailable: {e}",
                        mount.path.display()
                    ))
                })?;
                push_volume_mount(&mut mounts, &mount.path, !mount.writable);
            }
        }
    }

    mounts.extend([
        BindMount {
            source: status_path.to_path_buf(),
            target: PathBuf::from(CONTAINER_STATUS_PATH),
            read_only: false,
        },
        BindMount {
            source: exec_helper.to_path_buf(),
            target: PathBuf::from(CONTAINER_EXEC_HELPER_PATH),
            read_only: true,
        },
    ]);

    if let Some(mirror_dir) = container.mirror_dir {
        push_volume_mount(&mut mounts, mirror_dir, true);
    }
    for extra in container.extra_mirror_dirs {
        if container.mirror_dir != Some(extra.as_path()) {
            push_volume_mount(&mut mounts, extra, true);
        }
    }
    if let Some(cred_socket) = container.cred_socket {
        // Expose the helper and ephemeral credential socket at their exact host
        // paths only for phases that carry Git credentials or relay access.
        if exec_helper != Path::new(CONTAINER_EXEC_HELPER_PATH) {
            push_volume_mount(&mut mounts, exec_helper, true);
        }
        push_volume_mount(&mut mounts, cred_socket, false);
    }
    if let Some(secrets_dir) = container.secrets_dir {
        push_volume_mount(&mut mounts, secrets_dir, true);
    }

    if let ContainerStorage::Legacy(cargo_home) = container.storage {
        mount_legacy_toolchain(&mut mounts, &container.host_env.home, cargo_home)?;
    }

    container.private.check(&mounts)?;

    let env: BTreeMap<_, _> = env
        .iter()
        .map(|(key, value)| {
            let value = if key == "PATH" {
                container_path(value)
            } else {
                value.clone()
            };
            (key.clone(), value)
        })
        .collect();
    let (engine_env, helper_env) = if env.iter().all(|(k, v)| Podman::env_file_supports(k, v)) {
        (env, BTreeMap::new())
    } else {
        (BTreeMap::new(), env)
    };

    let mut command = vec![
        OsString::from(CONTAINER_EXEC_HELPER_PATH),
        OsString::from(EXEC_WAIT_SUBCOMMAND),
        OsString::from(CONTAINER_STATUS_PATH),
    ];
    if !helper_env.is_empty() {
        command.push(OsString::from("--read-env"));
    }
    command.push(OsString::from("--"));
    command.extend(argv.iter().map(OsString::from));
    let spec = ContainerSpec {
        image: container.image.to_string(),
        name: Some(container.name.clone()),
        argv: command,
        mounts,
        env: engine_env.into(),
        workdir: Some(work_dir.to_path_buf()),
        network: if container.offline {
            Network::None
        } else {
            Network::Host
        },
        labels: BTreeMap::from([(
            transient::OWNER_LABEL_KEY.to_string(),
            transient::OWNER_LABEL_VALUE.to_string(),
        )]),
        init: true,
        remove_on_exit: true,
        keep_host_ids: true,
        clear_entrypoint: true,
        disable_selinux_labels: true,
        ..ContainerSpec::default()
    };
    Ok((spec, helper_env))
}

// Transport the environment through a private FD when it doesn't fit
// Podman's line format. The byte count lets the helper read the frame without
// waiting for the container runtime to close the attached stdin stream.
pub(super) fn stage_helper_env(env: &BTreeMap<String, String>) -> std::io::Result<File> {
    if env
        .iter()
        .any(|(key, value)| key.is_empty() || key.contains(['=', '\0']) || value.contains('\0'))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid container environment entry",
        ));
    }
    let mut input = tempfile::tempfile()?;
    let len: u64 = env
        .iter()
        .map(|(key, value)| (key.len() + value.len() + 2) as u64)
        .sum();
    input.write_all(&len.to_le_bytes())?;
    for (key, value) in env {
        write!(input, "{key}={value}\0")?;
    }
    input.rewind()?;
    Ok(input)
}

fn mount_legacy_toolchain(
    mounts: &mut Vec<BindMount>,
    home: &Path,
    backing_cargo_home: &Path,
) -> Result<()> {
    // Never bind-mount the host `~/.cargo` directory itself: mount the single
    // volume-wide Barge-managed Cargo home (`barged/cargo-home/shared`)
    // read-write at `$HOME/.cargo` and bind-mount only the enumerated
    // non-credential host entries (`bin`, `registry`, `git`, `config.toml`,
    // `config`, `.package-cache`, etc.) on top. This fails closed on `read_dir`
    // errors, shares new top-level Cargo files and `.package-cache` locking
    // across all repositories and concurrent slots, creates zero mountpoints in
    // host `~/.cargo`, and keeps existing credentials, atomic replacements, and
    // newly created `credentials.*` variants outside the container's mount
    // namespace.
    let cargo_home = home.join(".cargo");
    if cargo_home.is_dir() {
        fs::create_dir_all(backing_cargo_home).map_err(|error| {
            Error::new(format!(
                "cannot create shared container Cargo home {}: {error}",
                backing_cargo_home.display()
            ))
        })?;
        mounts.push(BindMount {
            source: backing_cargo_home.to_path_buf(),
            target: cargo_home.clone(),
            read_only: false,
        });

        let entries = fs::read_dir(&cargo_home).map_err(|error| {
            Error::new(format!(
                "cannot read {} to filter Cargo credentials: {error}",
                cargo_home.display()
            ))
        })?;
        let mut mount_names: BTreeSet<OsString> = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                Error::new(format!(
                    "cannot enumerate {} to filter Cargo credentials: {error}",
                    cargo_home.display()
                ))
            })?;
            let name = entry.file_name();
            if !is_cargo_credential_entry(&name) {
                mount_names.insert(name);
            }
        }
        // Always ensure and mount the shared host cache dirs and lock files so
        // concurrent slots and host Cargo share one stable lock inode even if
        // a run starts before host Cargo has created `.package-cache`.
        for sub in CARGO_SHARED_CACHE_DIRS {
            let dir = cargo_home.join(sub);
            fs::create_dir_all(&dir).map_err(|error| {
                Error::new(format!(
                    "cannot create Cargo cache dir {}: {error}",
                    dir.display()
                ))
            })?;
            mount_names.insert(OsString::from(sub));
        }
        for lock_file in CARGO_SHARED_LOCK_FILES {
            let path = cargo_home.join(lock_file);
            if !path.is_dir() {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(&path)
                    .map_err(|error| {
                        Error::new(format!(
                            "cannot ensure Cargo lock file {}: {error}",
                            path.display()
                        ))
                    })?;
                mount_names.insert(OsString::from(lock_file));
            }
        }
        for name in mount_names {
            let target = cargo_home.join(&name);
            if target.exists() {
                // Cargo needs to populate its caches and open the shared locks
                // for writing. Tools, configuration and other entries are inputs.
                let writable = CARGO_SHARED_CACHE_DIRS
                    .into_iter()
                    .chain(CARGO_SHARED_LOCK_FILES.iter().copied())
                    .any(|entry| name == entry);
                push_volume_mount(mounts, &target, !writable);
            }
        }
    }

    let rustup_home = home.join(".rustup");
    if rustup_home.exists() {
        push_volume_mount(mounts, &rustup_home, true);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerLauncher {
    DirectPodman,
    TransientSystemdUnit,
}

/// Interpret the finished wait status of a containerized command using the
/// parent's pre-opened status file handle written by `/.barge-exec`, falling
/// back to the Podman process status for direct launches when the container was
/// killed externally. A transient unit without a valid report is infrastructure.
fn interpret_container_exit(
    status_file: &mut File,
    status_path: &Path,
    status: std::process::ExitStatus,
    launcher: ContainerLauncher,
) -> RunOutcome {
    let mut text = String::new();
    let read_ok = status_file.seek(SeekFrom::Start(0)).is_ok()
        && status_file.read_to_string(&mut text).is_ok();
    let _ = fs::remove_file(status_path);
    if read_ok {
        let trimmed = text.trim();
        if let Some(rest) = trimmed.strip_prefix("exit ") {
            if let Ok(code) = rest.parse::<i32>() {
                return RunOutcome::Exited { code };
            }
        }
        if let Some(rest) = trimmed.strip_prefix("signal ") {
            if let Ok(signal) = rest.parse::<i32>() {
                if (1..=64).contains(&signal) {
                    return RunOutcome::Signalled { signal };
                }
            }
        }
        if let Some(reason) = trimmed.strip_prefix("spawn_error ") {
            return RunOutcome::Infrastructure {
                stage: RunStage::Running,
                reason: reason.to_string(),
            };
        }
    }
    if launcher == ContainerLauncher::TransientSystemdUnit {
        return RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason: format!(
                "transient run unit ended without a valid command status report (systemd-run status {status})"
            ),
        };
    }
    if let Some(signal) = status.signal() {
        return RunOutcome::Signalled { signal };
    }
    if let Some(code) = status.code() {
        if (129..=192).contains(&code) {
            return RunOutcome::Signalled { signal: code - 128 };
        }
        // Without the helper's report, this exit came from the launcher or podman,
        // not from the command. A launch failure must not read as an exit code.
        return RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason: format!("container ended without reporting its status (exit {code})"),
        };
    }
    RunOutcome::Infrastructure {
        stage: RunStage::Running,
        reason: format!("container process ended with unknown status {status}"),
    }
}

/// How long a containerized run may take to stop before its process group is
/// killed, and the pause between stop attempts while it winds down.
const REAP_TIMEOUT: Duration = Duration::from_secs(30);
const REAP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopExpectation {
    Expected,
    Unexpected,
}

/// End a run whose outcome is decided (cancel, budget, or a failed wait). A
/// containerized run reports `outcome` only once its container is gone and its
/// transient unit is inactive or collected; otherwise it reports an
/// infrastructure failure. A direct run is killed as before.
fn end_run(
    container: Option<&ContainerRun<'_>>,
    child: &mut Running,
    outcome: RunOutcome,
) -> RunOutcome {
    let Some(spec) = container else {
        child.terminate_group(TERM_GRACE);
        return outcome;
    };
    let stop_expectation = match &outcome {
        RunOutcome::Cancelled | RunOutcome::BudgetExpired => StopExpectation::Expected,
        _ => StopExpectation::Unexpected,
    };
    match reap_container(spec.host_env, &spec.name, child, stop_expectation) {
        Ok(()) => outcome,
        Err(reason) => RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason,
        },
    }
}

/// Stop a containerized run and verify both its unit and its container are gone.
///
/// The unit is stopped again and again until its `systemd-run` client exits. That
/// client waits for the unit, so its exit proves the unit has ended, even when
/// the unit registered late or the cancel arrived before the unit existed. The
/// unit state and container are then checked; expected stops also allow the unit
/// to have been collected before `systemctl` queries it.
fn reap_container(
    host: &HostEnv,
    name: &str,
    child: &mut Running,
    stop_expectation: StopExpectation,
) -> std::result::Result<(), String> {
    // Graceful first: SIGTERM reaches the helper, which forwards it to the command.
    let engine = transient::engine(host);
    if engine.stop(name, 2).is_err() {
        // The direct client may stay alive until the container has been removed.
        let _ = engine.kill(name);
        let _ = engine.remove(name);
    }
    wait_for_unit_client(host, name, child, |round| {
        // Direct runs have no unit to stop, so the kill and removal are retried
        // about once a second until the client exits or the deadline passes.
        if !host.transient_units && round.is_multiple_of(10) {
            let _ = engine.kill(name);
            let _ = engine.remove(name);
        }
    })?;
    verify_unit_inactive(host, name, stop_expectation)?;
    transient::remove_container(host, name)
}

/// End a native command under its unit (cancel, budget). The unit is stopped
/// until its `systemd-run` client exits, then checked, as a container is.
fn end_native_unit(unit: &NativeUnit<'_>, child: &mut Running, outcome: RunOutcome) -> RunOutcome {
    let stop_expectation = match &outcome {
        RunOutcome::Cancelled | RunOutcome::BudgetExpired => StopExpectation::Expected,
        _ => StopExpectation::Unexpected,
    };
    let verified = wait_for_unit_client(unit.host_env, &unit.name, child, |_| {})
        .and_then(|()| verify_unit_inactive(unit.host_env, &unit.name, stop_expectation));
    match verified {
        Ok(()) => outcome,
        Err(reason) => RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason,
        },
    }
}

/// Stop `name`'s unit until the `systemd-run` client that owns it exits. That
/// client waits for the unit, so its exit proves the unit has ended, even when
/// the unit registered late. `between` runs before each retry.
fn wait_for_unit_client(
    host: &HostEnv,
    name: &str,
    child: &mut Running,
    mut between: impl FnMut(u32),
) -> std::result::Result<(), String> {
    let deadline = Instant::now() + REAP_TIMEOUT;
    let mut round: u32 = 0;
    while !matches!(child.try_wait(), Ok(Some(_))) {
        if Instant::now() >= deadline {
            child.kill_group();
            return Err(format!(
                "run {name} did not stop within {}s",
                REAP_TIMEOUT.as_secs()
            ));
        }
        transient::stop_unit(host, name);
        round += 1;
        between(round);
        thread::sleep(REAP_POLL);
    }
    Ok(())
}

/// Fail unless `name`'s unit is inactive or collected. Collection counts as
/// ended only when a stop was expected.
fn verify_unit_inactive(
    host: &HostEnv,
    name: &str,
    stop_expectation: StopExpectation,
) -> std::result::Result<(), String> {
    match transient::unit_active(host, name) {
        Ok(false) => Ok(()),
        Ok(true) => Err(format!("run unit {name} is still active after it ended")),
        Err(transient::UnitActiveError::Missing { .. })
            if stop_expectation == StopExpectation::Expected =>
        {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Environment variables owned by the executor; callers cannot override them.
const RESERVED_ENV_VARS: &[&str] = &["TMPDIR", "TMP", "TEMP", "HOME", "PATH", "USER"];
const LEGACY_TARGET_VAR: &str = "CARGO_TARGET_DIR";

const TERM_GRACE: Duration = Duration::from_millis(500);

/// Minimal host environment passed through to remote runs (`HOME`, `PATH`, `USER`).
/// Injectable so tests never mutate process-global environment variables.
#[derive(Debug, Clone)]
pub struct HostEnv {
    pub home: PathBuf,
    pub path: String,
    pub user: String,
    /// Run podman as transient systemd user units (`systemd-run --user`), which
    /// keeps it outside `barged`'s sandbox. Off where there is no user manager.
    pub transient_units: bool,
}

impl HostEnv {
    /// Capture `HOME`, `PATH` and `USER` from the current unprivileged user.
    /// Transient units are used on Linux, where the user manager exists.
    pub fn from_process() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        let user = std::env::var("USER").unwrap_or_default();
        Self {
            home,
            path,
            user,
            transient_units: cfg!(target_os = "linux"),
        }
    }

    /// Build `PATH` with `~/.cargo/bin` prepended so `rustup` honours the
    /// repository's `rust-toolchain.toml`.
    pub(crate) fn path_with_cargo_bin(&self) -> String {
        let cargo_bin = self.home.join(".cargo/bin");
        let cargo_bin_str = cargo_bin.to_string_lossy();
        if self.path.is_empty() {
            cargo_bin_str.into_owned()
        } else if self.path.split(':').any(|entry| entry == cargo_bin_str) {
            self.path.clone()
        } else {
            format!("{cargo_bin_str}:{}", self.path)
        }
    }
}

/// Failure modes of the budgeted toolchain probe.
#[derive(Debug)]
pub(crate) enum ToolchainFailure {
    Cancelled,
    Infrastructure(String),
}

/// Validate the caller's environment allowlist before starting a run.
pub(crate) fn validate_caller_env(
    env: &BTreeMap<String, String>,
    version: RunVersion,
) -> Result<()> {
    validate_env(env, |key| {
        RESERVED_ENV_VARS.contains(&key)
            || match version {
                RunVersion::V1 => key == LEGACY_TARGET_VAR,
                RunVersion::V2 => PLACE_VARS.contains(&key),
            }
    })
}

/// Operators can choose the tool path. Places and execution identity are fixed.
pub(crate) fn validate_operator_env(env: &BTreeMap<String, String>) -> Result<()> {
    validate_env(env, |key| {
        key != "PATH"
            && (RESERVED_ENV_VARS.contains(&key)
                || PLACE_VARS.contains(&key)
                || key == LEGACY_TARGET_VAR)
    })
    .map_err(|error| Error::new(format!("runs.env: {error}")))
}

fn validate_env(env: &BTreeMap<String, String>, is_reserved: impl Fn(&str) -> bool) -> Result<()> {
    for (key, value) in env {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(Error::new(format!("invalid environment key {key:?}")));
        }
        if value.contains('\0') {
            return Err(Error::new(format!(
                "environment variable {key:?} contains a NUL byte"
            )));
        }
        if is_reserved(key) {
            return Err(Error::new(format!(
                "environment variable {key:?} is managed by barged and cannot be overridden"
            )));
        }
    }
    Ok(())
}

/// Build the sanitized environment map for a run inside `build_root`.
pub(super) fn build_run_env(
    host: &HostEnv,
    mut env: BTreeMap<String, String>,
    operator_env: &BTreeMap<String, String>,
    build_root: &Path,
    places: Option<&RunPlaces>,
    git_https_rewrite: bool,
    git_https_rewrite_hosts: &[String],
) -> Result<BTreeMap<String, String>> {
    env.insert("HOME".to_string(), host.home.to_string_lossy().into_owned());
    env.insert("USER".to_string(), host.user.clone());
    let tmp_str = if let Some(places) = places {
        env.entry("PATH".to_string())
            .or_insert_with(|| host.path.clone());
        for (key, path) in PLACE_VARS
            .into_iter()
            .zip(places.directories(&build_root.join("checkout")))
        {
            env.insert(key.to_string(), path.to_string_lossy().into_owned());
        }
        places.scratch.path().to_string_lossy().into_owned()
    } else {
        let target_dir = build_root.join("target");
        let tmp_dir = build_root.join("tmp");
        for (label, dir) in [("target", &target_dir), ("tmp", &tmp_dir)] {
            fs::create_dir_all(dir).map_err(|error| {
                Error::new(format!(
                    "cannot create {label} directory {}: {error}",
                    dir.display()
                ))
            })?;
        }
        env.entry("PATH".to_string())
            .or_insert_with(|| host.path_with_cargo_bin());
        env.insert(
            LEGACY_TARGET_VAR.to_string(),
            target_dir.to_string_lossy().into_owned(),
        );
        tmp_dir.to_string_lossy().into_owned()
    };
    env.insert("TMPDIR".to_string(), tmp_str.clone());
    env.insert("TMP".to_string(), tmp_str.clone());
    env.insert("TEMP".to_string(), tmp_str);
    env.extend(operator_env.clone());

    if places.is_none() {
        env.entry("CARGO_NET_GIT_FETCH_WITH_CLI".to_string())
            .or_insert_with(|| "true".to_string());
        if git_https_rewrite {
            append_git_https_rewrites(&mut env, git_https_rewrite_hosts)?;
        }
    }

    Ok(env)
}

/// Append `url.https://<host>/.insteadOf` rewrites for `ssh://git@<host>/`
/// and `git@<host>:` after any existing `GIT_CONFIG_COUNT` entries.
pub(crate) fn append_git_https_rewrites(
    env: &mut BTreeMap<String, String>,
    hosts: &[String],
) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for raw_host in hosts {
        let host = raw_host.trim().to_ascii_lowercase();
        if host.is_empty() || !seen.insert(host.clone()) {
            continue;
        }
        let key = format!("url.https://{host}/.insteadOf");
        entries.push((key.clone(), format!("ssh://git@{host}/")));
        entries.push((key, format!("git@{host}:")));
    }
    append_git_config(env, &entries)
}

/// Append Barge's Git config entries after any entries supplied by the caller.
pub(crate) fn append_git_config(
    env: &mut BTreeMap<String, String>,
    entries: &[(String, String)],
) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }

    let caller_count = env
        .get("GIT_CONFIG_COUNT")
        .map(|count| {
            count.parse::<usize>().map_err(|_| {
                Error::new("GIT_CONFIG_COUNT must be a non-negative integer when Git URL rewriting is enabled")
            })
        })
        .transpose()?
        .unwrap_or(0);
    let total_count = caller_count
        .checked_add(entries.len())
        .ok_or_else(|| Error::new("GIT_CONFIG_COUNT is too large to append Barge Git config"))?;

    for (offset, (key, value)) in entries.iter().enumerate() {
        let index = caller_count + offset;
        env.insert(format!("GIT_CONFIG_KEY_{index}"), key.clone());
        env.insert(format!("GIT_CONFIG_VALUE_{index}"), value.clone());
    }
    env.insert("GIT_CONFIG_COUNT".to_string(), total_count.to_string());
    Ok(())
}

/// Verify the Rust toolchain when the repository declares `rust-toolchain.toml`
/// (or `rust-toolchain`) or the command invokes a Rust tool, bounded by
/// `budget` and `cancelled`.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_toolchain(
    checkout_dir: &Path,
    work_dir: &Path,
    command: &[String],
    env: &BTreeMap<String, String>,
    budget: RunBudget<'_>,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    native: Option<&NativeUnit<'_>>,
) -> std::result::Result<Option<String>, ToolchainFailure> {
    let has_toolchain_file = work_dir.ancestors().any(|dir| {
        dir.starts_with(checkout_dir)
            && (dir.join("rust-toolchain.toml").exists() || dir.join("rust-toolchain").exists())
    });
    let is_rust_command = command
        .first()
        .and_then(|arg| Path::new(arg).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "cargo" | "rustc" | "rustup" | "rustfmt" | "clippy-driver"
            )
        });
    if !has_toolchain_file && !is_rust_command {
        return Ok(None);
    }

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let out_capture = Arc::clone(&stdout_buf);
    let err_capture = Arc::clone(&stderr_buf);
    let probe_argv = vec!["rustc".to_string(), "--version".to_string()];

    let outcome = run_command_with_redaction(
        checkout_dir,
        work_dir,
        &probe_argv,
        env,
        budget,
        cancelled,
        container,
        native,
        None,
        None,
        move |stream, bytes| match stream {
            RunOutputStream::Stdout => {
                out_capture
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(&bytes);
            }
            RunOutputStream::Stderr => {
                err_capture
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(&bytes);
            }
            RunOutputStream::Unknown => {}
        },
    );

    match outcome {
        RunOutcome::Exited { code: 0 } => {
            let stdout = stdout_buf.lock().unwrap_or_else(PoisonError::into_inner);
            let version = String::from_utf8_lossy(&stdout).trim().to_string();
            Ok((!version.is_empty()).then_some(version))
        }
        RunOutcome::Cancelled => Err(ToolchainFailure::Cancelled),
        RunOutcome::BudgetExpired => Err(ToolchainFailure::Infrastructure(
            "toolchain probe exceeded run budget".to_string(),
        )),
        RunOutcome::Exited { code } => {
            let stderr = stderr_buf.lock().unwrap_or_else(PoisonError::into_inner);
            let detail = String::from_utf8_lossy(&stderr).trim().to_string();
            Err(ToolchainFailure::Infrastructure(if detail.is_empty() {
                format!("rustc --version failed with exit code {code}")
            } else {
                format!("toolchain setup failed: {detail}")
            }))
        }
        RunOutcome::Signalled { signal } => Err(ToolchainFailure::Infrastructure(format!(
            "toolchain probe terminated by signal {signal}"
        ))),
        RunOutcome::Infrastructure { reason, .. } => {
            Err(ToolchainFailure::Infrastructure(format!(
                "rust toolchain unavailable (ensure rustup is installed in ~/.cargo/bin): {reason}"
            )))
        }
        RunOutcome::Unknown => Err(ToolchainFailure::Infrastructure(
            "rust toolchain returned an unknown run outcome".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use barge::testing::TempDir;
    use barge_containers::Invocation;

    fn host_env(temp: &TempDir) -> HostEnv {
        HostEnv {
            home: temp.child("home"),
            path: "/usr/bin:/bin".to_string(),
            user: "barged-test".to_string(),
            transient_units: false,
        }
    }

    fn legacy_run_env(
        host: &HostEnv,
        caller_env: &BTreeMap<String, String>,
        build_root: &Path,
        git_https_rewrite: bool,
        git_https_rewrite_hosts: &[String],
    ) -> Result<BTreeMap<String, String>> {
        build_run_env(
            host,
            caller_env.clone(),
            &BTreeMap::new(),
            build_root,
            None,
            git_https_rewrite,
            git_https_rewrite_hosts,
        )
    }

    /// Containers run as the daemon's uid, so a socket anywhere in a mount is
    /// theirs to approve a pairing with.
    #[test]
    fn a_container_is_refused_rather_than_mount_the_socket_or_daemon_state() {
        let temp = TempDir::new("barged-private-mounts").unwrap();
        let host = host_env(&temp);
        let build = temp.child("build");
        let rustup = temp.folder("home/.rustup/barged").unwrap();
        let cargo_tool = temp.folder("home/.cargo/tool").unwrap();
        let linked = temp.child("linked");
        std::os::unix::fs::symlink(&rustup, &linked).unwrap();
        let cargo_home = temp.child("cargo-home/shared");
        let state = temp.folder("state").unwrap();
        let build_spec = |private: PrivatePaths| {
            let container = ContainerRun {
                image: "image",
                name: "private".into(),
                host_env: &host,
                build_root: &build,
                storage: ContainerStorage::Legacy(&cargo_home),
                offline: false,
                mirror_dir: None,
                extra_mirror_dirs: &[],
                exec_helper: &temp.child("helper"),
                cred_socket: None,
                secrets_dir: None,
                private: &private,
            };
            build_container_spec(
                &container,
                &temp.child("helper"),
                &temp.child("status"),
                &build.join("checkout"),
                &build,
                &[],
                &BTreeMap::new(),
            )
            .map(|_| ())
        };
        let refused = |private: PrivatePaths| {
            let error = build_spec(private).unwrap_err();
            assert!(error.message().contains("would expose"), "{error}");
        };

        let socket_at = |socket: PathBuf| PrivatePaths::new(vec![state.clone()], vec![socket]);
        build_spec(socket_at(temp.child("home/c.sock"))).unwrap();
        // The socket under each automatic toolchain mount, also by a symlink.
        for dir in [&rustup, &cargo_tool, &linked] {
            refused(socket_at(dir.join("c.sock")));
        }
        // A private directory inside a mount, and a mount inside it.
        for tree in [rustup.clone(), temp.child("home/.cargo")] {
            refused(PrivatePaths::new(vec![tree], Vec::new()));
        }

        // A config kept among Cargo's files is mounted by itself, from inside
        // the config directory.
        let config_file = temp.child("home/.cargo/barged.json");
        fs::write(
            &config_file,
            serde_json::json!({
                "listen": "127.0.0.1:0",
                "mode": "lan",
                "state_dir": state,
            })
            .to_string(),
        )
        .unwrap();
        refused(crate::Config::load(&config_file).unwrap().private_paths());
    }

    #[allow(clippy::too_many_arguments)]
    fn build_podman_run_args(
        container: &ContainerRun<'_>,
        exec_helper: &Path,
        status_path: &Path,
        checkout_dir: &Path,
        work_dir: &Path,
        argv: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Invocation> {
        let (spec, helper_env) = build_container_spec(
            container,
            exec_helper,
            status_path,
            checkout_dir,
            work_dir,
            argv,
            env,
        )?;
        assert!(helper_env.is_empty());
        Podman::from_process()
            .run(&spec, Duration::from_secs(1))
            .map_err(|error| Error::new(error.to_string()))
    }

    #[test]
    fn preserves_the_legacy_run_environment_with_git_https_rewriting() {
        let temp = TempDir::new("barged-run-env-defaults").unwrap();
        let host = host_env(&temp);
        let build = temp.child("build");
        let hosts = vec!["github.com".to_string()];
        let env = legacy_run_env(&host, &BTreeMap::new(), &build, true, &hosts).unwrap();
        let tmp = build.join("tmp").display().to_string();
        let expected = BTreeMap::from([
            ("CARGO_NET_GIT_FETCH_WITH_CLI".into(), "true".into()),
            (
                "CARGO_TARGET_DIR".into(),
                build.join("target").display().to_string(),
            ),
            ("GIT_CONFIG_COUNT".into(), "2".into()),
            (
                "GIT_CONFIG_KEY_0".into(),
                "url.https://github.com/.insteadOf".into(),
            ),
            (
                "GIT_CONFIG_KEY_1".into(),
                "url.https://github.com/.insteadOf".into(),
            ),
            ("GIT_CONFIG_VALUE_0".into(), "ssh://git@github.com/".into()),
            ("GIT_CONFIG_VALUE_1".into(), "git@github.com:".into()),
            ("HOME".into(), host.home.display().to_string()),
            (
                "PATH".into(),
                format!("{}/.cargo/bin:/usr/bin:/bin", host.home.display()),
            ),
            ("USER".into(), "barged-test".into()),
            ("TMPDIR".into(), tmp.clone()),
            ("TMP".into(), tmp.clone()),
            ("TEMP".into(), tmp),
        ]);
        assert_eq!(env, expected);
    }

    #[test]
    fn appends_rewrite_entries_after_caller_git_config() {
        let temp = TempDir::new("barged-run-env-merge").unwrap();
        let caller_env = BTreeMap::from([
            ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                "credential.helper".to_string(),
            ),
            ("GIT_CONFIG_VALUE_0".to_string(), "store".to_string()),
        ]);
        let hosts = vec!["github.com".to_string()];
        let env = legacy_run_env(
            &host_env(&temp),
            &caller_env,
            &temp.child("build"),
            true,
            &hosts,
        )
        .unwrap();

        assert_eq!(env.get("GIT_CONFIG_COUNT").unwrap(), "3");
        assert_eq!(env.get("GIT_CONFIG_KEY_0").unwrap(), "credential.helper");
        assert_eq!(env.get("GIT_CONFIG_VALUE_0").unwrap(), "store");
        assert_eq!(
            env.get("GIT_CONFIG_KEY_1").unwrap(),
            "url.https://github.com/.insteadOf"
        );
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_1").unwrap(),
            "ssh://git@github.com/"
        );
        assert_eq!(env.get("GIT_CONFIG_VALUE_2").unwrap(), "git@github.com:");
    }

    #[test]
    fn disabled_rewriting_does_not_change_git_config() {
        let temp = TempDir::new("barged-run-env-disabled").unwrap();
        let caller_env = BTreeMap::from([
            ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                "init.defaultBranch".to_string(),
            ),
            ("GIT_CONFIG_VALUE_0".to_string(), "main".to_string()),
        ]);
        let env = legacy_run_env(
            &host_env(&temp),
            &caller_env,
            &temp.child("build"),
            false,
            &["github.com".to_string()],
        )
        .unwrap();

        assert_eq!(env.get("GIT_CONFIG_COUNT").unwrap(), "1");
        assert_eq!(env.get("GIT_CONFIG_VALUE_0").unwrap(), "main");
        assert_eq!(env.get("CARGO_NET_GIT_FETCH_WITH_CLI").unwrap(), "true");
        assert!(!env.contains_key("GIT_CONFIG_KEY_1"));
    }

    #[test]
    fn legacy_env_preserves_explicit_cargo_net_git_fetch_with_cli() {
        let temp = TempDir::new("barged-run-env-cargo-cli-override").unwrap();
        let caller_env = BTreeMap::from([(
            "CARGO_NET_GIT_FETCH_WITH_CLI".to_string(),
            "false".to_string(),
        )]);
        let env = legacy_run_env(
            &host_env(&temp),
            &caller_env,
            &temp.child("build"),
            false,
            &[],
        )
        .unwrap();

        assert_eq!(env.get("CARGO_NET_GIT_FETCH_WITH_CLI").unwrap(), "false");
    }

    #[test]
    fn invalid_caller_git_config_count_is_refused() {
        let temp = TempDir::new("barged-run-env-invalid-count").unwrap();
        let caller_env = BTreeMap::from([("GIT_CONFIG_COUNT".to_string(), "many".to_string())]);
        let error = legacy_run_env(
            &host_env(&temp),
            &caller_env,
            &temp.child("build"),
            true,
            &["github.com".to_string()],
        )
        .unwrap_err();

        assert!(error.to_string().contains("GIT_CONFIG_COUNT"));
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).expect("write script");
        let mut perms = fs::metadata(&path).expect("script metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod script");
        path
    }

    /// Stage the static helper through a temporary name in the same
    /// directory, then rename into place — the same shape production
    /// `prepare_exec_helper` uses (it persists a `NamedTempFile` instead,
    /// closing the returned file after the rename).
    #[cfg(has_static_exec_helper)]
    fn stage_static_helper(dir: &Path) -> PathBuf {
        let helper = dir.join("exec-helper");
        let staged = dir.join(".exec-helper.staged");
        fs::write(&staged, STATIC_EXEC_HELPER).expect("write static helper");
        let mut perms = fs::metadata(&staged).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&staged, perms).expect("chmod 755");
        fs::rename(&staged, &helper).expect("rename static helper into place");
        helper
    }

    /// Retry an exec that lost the race with a fork-inherited write
    /// descriptor. A child another thread forked while this test was staging
    /// the helper still holds a copy of the staging write descriptor until
    /// it execs, and execve of a file open for writing fails ETXTBSY until
    /// then. The copy clears at that child's exec, which in these tests is
    /// milliseconds away; the bounded retry (100 attempts, 2 ms apart)
    /// covers that ordinary fork-to-exec gap, but a child parked pre-exec
    /// for longer would still fail. It narrows the race to a sub-second
    /// window rather than eliminating it in principle.
    #[cfg(has_static_exec_helper)]
    fn retry_text_busy<T>(mut run: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
        for attempt in 0..100 {
            match run() {
                Ok(value) => return Ok(value),
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempt + 1 < 100 => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the loop returns on every path")
    }

    #[cfg(has_static_exec_helper)]
    fn helper_spawn(command: &mut Command) -> std::io::Result<std::process::Child> {
        retry_text_busy(|| command.spawn())
    }

    #[cfg(has_static_exec_helper)]
    fn helper_status(command: &mut Command) -> std::io::Result<std::process::ExitStatus> {
        retry_text_busy(|| command.status())
    }

    #[cfg(has_static_exec_helper)]
    fn helper_output(command: &mut Command) -> std::io::Result<std::process::Output> {
        retry_text_busy(|| command.output())
    }

    #[test]
    fn generic_podman_mounts_tools_read_only_by_default_and_fails_if_missing() {
        use barge::FakeOs;
        use barge::{Barge, VolumeRegistration};
        let temp = TempDir::new("barged-generic-mounts").unwrap();
        let volume = temp.child("volume");
        let build = temp.child("build");
        let checkout = build.join("checkout");
        let read_only = temp.child("tools-ro");
        let rustup_home = temp.child(".rustup");
        let writable = temp.child("tools-rw");
        for path in [&volume, &checkout, &read_only, &rustup_home, &writable] {
            fs::create_dir_all(path).unwrap();
        }
        let os = Arc::new(FakeOs::with_volume(
            &volume,
            "11111111-2222-3333-4444-555555555555",
            50 << 30,
        ));
        let barge =
            Barge::open_with(temp.child("state"), os, Arc::new(barge::SystemClock::new())).unwrap();
        barge
            .register_volume(
                VolumeRegistration::new("Builds", &volume)
                    .reserve_bytes(1 << 30)
                    .floor_bytes(64 << 20),
            )
            .unwrap();
        let places = RunPlaces::create(&barge, "Builds", &build)
            .unwrap_or_else(|error| panic!("{}", error.reason));
        let mounts = vec![
            serde_json::from_value(serde_json::json!({ "path": read_only })).unwrap(),
            serde_json::from_value(serde_json::json!({ "path": rustup_home })).unwrap(),
            barge_machine::RunMount {
                path: writable.clone(),
                writable: true,
            },
        ];
        let host = host_env(&temp);
        let helper = temp.child("helper");
        let status = temp.child("status");
        let container = ContainerRun {
            image: "image",
            name: "test".into(),
            host_env: &host,
            build_root: &build,
            storage: ContainerStorage::Generic(&places, &mounts),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };
        let args = build_podman_run_args(
            &container,
            &helper,
            &status,
            &checkout,
            &checkout,
            &[],
            &BTreeMap::new(),
        )
        .unwrap();
        let args: Vec<_> = args.arguments().map(OsStr::to_owned).collect();
        for path in [&read_only, &rustup_home] {
            assert!(args.contains(&OsString::from(format!(
                "{}:{}:ro",
                path.display(),
                path.display()
            ))));
        }
        assert!(args.contains(&OsString::from(format!(
            "{}:{}",
            writable.display(),
            writable.display()
        ))));
        fs::remove_dir(&read_only).unwrap();
        assert!(build_podman_run_args(
            &container,
            &helper,
            &status,
            &checkout,
            &checkout,
            &[],
            &BTreeMap::new()
        )
        .unwrap_err()
        .to_string()
        .contains("runs.mounts"));
    }

    #[test]
    fn podman_run_args_mount_expected_paths_and_exclude_credentials_and_config_dir() {
        let temp = barge::testing::TempDir::new("barged-podman-args").expect("temp dir");
        let home = temp.child("home");
        let cargo_home = home.join(".cargo");
        let cargo_bin = cargo_home.join("bin");
        let cargo_registry = cargo_home.join("registry");
        let cargo_git = cargo_home.join("git");
        let rustup_home = home.join(".rustup");
        let config_dir = home.join(".config/barged");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        let mirror_dir = temp.child("mirror");
        for dir in [
            &cargo_bin,
            &cargo_registry,
            &cargo_git,
            &rustup_home,
            &config_dir,
            &checkout_dir,
            &mirror_dir,
        ] {
            fs::create_dir_all(dir).expect("create dir");
        }
        fs::write(config_dir.join("clients.json"), "{}").expect("write config");
        fs::write(
            cargo_home.join("credentials.toml"),
            "[registry]\ntoken = \"secret-token\"\n",
        )
        .expect("write credentials.toml");
        let cargo_config = cargo_home.join("config.toml");
        let legacy_cargo_config = cargo_home.join("config");
        let other_cargo_entry = cargo_home.join("extra-tools");
        fs::write(&cargo_config, "[net]\nretry = 2\n").expect("write cargo config.toml");
        fs::write(&legacy_cargo_config, "[net]\nretry = 2\n").expect("write legacy config");
        fs::create_dir(&other_cargo_entry).expect("create extra tools directory");
        fs::write(
            cargo_home.join("credentials"),
            "[registry]\ntoken = \"legacy-secret\"\n",
        )
        .expect("write legacy credentials");

        let host_env = HostEnv {
            home: home.clone(),
            path: "/custom/bin".to_string(),
            user: "tester".to_string(),
            transient_units: false,
        };
        let mut caller_env = BTreeMap::new();
        caller_env.insert("FOO".to_string(), "bar".to_string());
        caller_env.insert("RUSTUP_TOOLCHAIN".to_string(), "1.97.1".to_string());
        let run_env =
            legacy_run_env(&host_env, &caller_env, &build_root, false, &[]).expect("build run env");

        let helper = temp.child("barged-helper");
        let shared_cargo = temp.child("cargo-home/shared");
        let status_path = container_status_path(&build_root, "barge-run-cmd-run_42");
        let container = ContainerRun {
            image: "localhost/barge-run:fedora45",
            name: container_name("run_42", ContainerPhase::Command),
            host_env: &host_env,
            build_root: &build_root,
            storage: ContainerStorage::Legacy(&shared_cargo),
            offline: false,
            mirror_dir: Some(&mirror_dir),
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };
        let argv = vec!["cargo".to_string(), "test".to_string()];
        let invocation = build_podman_run_args(
            &container,
            &helper,
            &status_path,
            &checkout_dir,
            &checkout_dir,
            &argv,
            &run_env,
        )
        .expect("build podman run args");
        let args: Vec<String> = invocation
            .arguments()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            &args[..11],
            &[
                "run",
                "--rm",
                "--init",
                "--userns=keep-id",
                "--network=host",
                "--security-opt=label=disable",
                "--entrypoint=",
                "--name",
                "barge-run-cmd-run_42",
                "--workdir",
                checkout_dir.to_str().expect("utf8 checkout"),
            ]
        );

        let volumes: Vec<&str> = args
            .windows(2)
            .filter_map(|pair| (pair[0] == "--volume").then_some(pair[1].as_str()))
            .collect();
        let target_dir = build_root.join("target");
        let tmp_dir = build_root.join("tmp");
        let status_dir = container_status_dir(&build_root);
        assert!(volumes
            .contains(&format!("{}:{}", checkout_dir.display(), checkout_dir.display()).as_str()));
        assert!(volumes
            .contains(&format!("{}:{}", target_dir.display(), target_dir.display()).as_str()));
        assert!(volumes.contains(&format!("{}:{}", tmp_dir.display(), tmp_dir.display()).as_str()));
        assert!(volumes
            .contains(&format!("{}:{CONTAINER_STATUS_PATH}", status_path.display()).as_str()));
        assert!(
            !volumes
                .contains(&format!("{}:{}", status_dir.display(), status_dir.display()).as_str()),
            "status directory itself must not be mounted into the container: {volumes:?}"
        );
        assert!(volumes
            .contains(&format!("{}:{CONTAINER_EXEC_HELPER_PATH}:ro", helper.display()).as_str()));
        assert!(volumes
            .contains(&format!("{}:{}:ro", mirror_dir.display(), mirror_dir.display()).as_str()));
        assert!(volumes
            .contains(&format!("{}:{}", shared_cargo.display(), cargo_home.display()).as_str()));
        for tool in [
            &cargo_bin,
            &cargo_config,
            &legacy_cargo_config,
            &other_cargo_entry,
            &rustup_home,
        ] {
            assert!(volumes.contains(&format!("{}:{}:ro", tool.display(), tool.display()).as_str()));
        }
        assert!(volumes.contains(
            &format!("{}:{}", cargo_registry.display(), cargo_registry.display()).as_str()
        ));
        assert!(
            volumes.contains(&format!("{}:{}", cargo_git.display(), cargo_git.display()).as_str())
        );
        for lock_file in CARGO_SHARED_LOCK_FILES {
            let lock_path = cargo_home.join(lock_file);
            assert!(
                lock_path.is_file(),
                "expected {lock_file} to be pre-created on host"
            );
            assert!(
                volumes
                    .contains(&format!("{}:{}", lock_path.display(), lock_path.display()).as_str()),
                "expected {lock_file} bind mount for cross-slot/host lock sharing: {volumes:?}"
            );
        }
        for volume in &volumes {
            let (source, _) = volume
                .split_once(':')
                .expect("bind mount uses source:target");
            if let Ok(entry) = Path::new(source).strip_prefix(&cargo_home) {
                let writable = [
                    "registry",
                    "git",
                    ".package-cache",
                    ".package-cache-mutate",
                    ".global-cache",
                ];
                assert!(
                    volume.ends_with(":ro") || writable.iter().any(|name| entry == Path::new(name)),
                    "unexpected writable host Cargo mount: {volume}"
                );
            }
        }
        assert!(
            !volumes.iter().any(|v| {
                v.contains(".config/barged")
                    || v.contains("credentials")
                    || *v == format!("{}:{}", cargo_home.display(), cargo_home.display())
                    || *v == format!("{}:{}", home.display(), home.display())
            }),
            "home, host ~/.cargo itself, credentials*, or barged config dir must never be mounted: {volumes:?}"
        );

        assert!(args
            .windows(2)
            .any(|pair| pair == ["--env-file", "/dev/stdin"]));
        assert!(!args.iter().any(|arg| arg == "FOO=bar"));
        let expected_path = container_path(run_env.get("PATH").expect("PATH"));
        let mut expected_env = run_env.clone();
        expected_env.insert("PATH".into(), expected_path);
        let (spec, _) = build_container_spec(
            &container,
            &helper,
            &status_path,
            &checkout_dir,
            &checkout_dir,
            &argv,
            &run_env,
        )
        .expect("build container spec");
        assert_eq!(spec.env, expected_env.clone().into());
        let entries: Vec<_> = expected_env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let envs: Vec<_> = entries.iter().map(String::as_str).collect();
        assert!(envs.contains(&"FOO=bar"));
        assert!(envs.contains(&"RUSTUP_TOOLCHAIN=1.97.1"));
        assert!(envs.contains(&format!("HOME={}", home.display()).as_str()));
        assert!(envs.contains(&format!("CARGO_TARGET_DIR={}", target_dir.display()).as_str()));
        assert!(envs.contains(&format!("TMPDIR={}", tmp_dir.display()).as_str()));
        let path_env = envs
            .iter()
            .find(|e| e.starts_with("PATH="))
            .expect("PATH env present");
        assert!(path_env.contains(&cargo_bin.to_string_lossy().into_owned()));
        assert!(path_env.contains("/usr/local/bin"));
        assert!(path_env.contains("/usr/bin"));

        let image_pos = args
            .iter()
            .position(|a| a == "localhost/barge-run:fedora45")
            .expect("image arg present");
        assert_eq!(
            &args[image_pos + 1..image_pos + 4],
            &[
                CONTAINER_EXEC_HELPER_PATH,
                EXEC_WAIT_SUBCOMMAND,
                CONTAINER_STATUS_PATH,
            ]
        );
        assert_eq!(&args[args.len() - 3..], &["--", "cargo", "test"]);
    }

    #[test]
    fn podman_run_args_fail_closed_when_cargo_home_is_unreadable() {
        let temp = barge::testing::TempDir::new("barged-podman-unreadable-cargo").expect("temp");
        let home = temp.child("home");
        let cargo_home = home.join(".cargo");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        fs::create_dir_all(&cargo_home).expect("create cargo_home");
        fs::create_dir_all(&checkout_dir).expect("create checkout");
        let mut perms = fs::metadata(&cargo_home).expect("meta").permissions();
        perms.set_mode(0o000);
        fs::set_permissions(&cargo_home, perms).expect("chmod 000");

        let host_env = HostEnv {
            home: home.clone(),
            path: "/usr/bin:/bin".to_string(),
            user: "tester".to_string(),
            transient_units: false,
        };
        let run_env =
            legacy_run_env(&host_env, &BTreeMap::new(), &build_root, false, &[]).expect("run env");
        let helper = temp.child("barged-helper");
        let shared_cargo = temp.child("cargo-home/shared");
        let status_path = container_status_path(&build_root, "barge-run-cmd-unreadable");
        let container = ContainerRun {
            image: "localhost/barge-run:fedora45",
            name: container_name("unreadable", ContainerPhase::Command),
            host_env: &host_env,
            build_root: &build_root,
            storage: ContainerStorage::Legacy(&shared_cargo),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };

        let result = build_podman_run_args(
            &container,
            &helper,
            &status_path,
            &checkout_dir,
            &checkout_dir,
            &["true".to_string()],
            &run_env,
        );

        let mut restore = fs::metadata(&cargo_home).expect("meta").permissions();
        restore.set_mode(0o755);
        fs::set_permissions(&cargo_home, restore).expect("restore perms");

        // Running as root ignores chmod 000; otherwise fail closed.
        // SAFETY: `geteuid()` has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 {
            let err = result.expect_err("unreadable ~/.cargo must fail closed");
            assert!(
                err.message().contains("filter Cargo credentials"),
                "unexpected error: {}",
                err.message()
            );
        }
    }

    #[cfg(has_static_exec_helper)]
    #[test]
    fn staged_helper_environment_preserves_multiline_values_and_closes_stdin() {
        let temp = barge::testing::TempDir::new("barged-helper-env").expect("temp dir");
        let status = temp.child("status");
        let values = BTreeMap::from([("PAYLOAD".to_string(), " first\nsecond\r".to_string())]);
        let helper = stage_static_helper(temp.path());
        let output = helper_output(
            Command::new(&helper)
                .arg(EXEC_WAIT_SUBCOMMAND)
                .arg(&status)
                .args(["--read-env", "--", "/bin/sh", "-c",
                    r#"if IFS= read -r unused; then exit 20; fi; printf '%s/%s' "$PAYLOAD" "$IMAGE_VAR""#])
                .env("PAYLOAD", "image default")
                .env("IMAGE_VAR", "kept")
                .stdin(stage_helper_env(&values).unwrap()),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b" first\nsecond\r/kept");
        assert_eq!(fs::read_to_string(status).unwrap(), "exit 0\n");
    }

    #[cfg(has_static_exec_helper)]
    #[test]
    fn static_exec_helper_forwards_sigterm_to_child_process_group_and_preserves_exit_status() {
        use std::io::{BufRead, BufReader};

        let temp = barge::testing::TempDir::new("barged-static-helper-sig").expect("temp dir");
        let helper = stage_static_helper(temp.path());

        let status_path = temp.child("status");
        let trap_out = temp.child("sigterm-seen");
        let mut child = helper_spawn(
            Command::new(&helper)
                .args([
                    EXEC_WAIT_SUBCOMMAND,
                    status_path.to_str().expect("utf8 status"),
                    "--",
                    "/bin/sh",
                    "-c",
                    &format!(
                        "trap 'echo got-sigterm > \"{}\"; exit 0' TERM; echo ready; while true; do sleep 0.05; done",
                        trap_out.display()
                    ),
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )
        .expect("spawn static helper");

        let mut reader = BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read ready");
        assert_eq!(line.trim(), "ready");

        // Send SIGTERM to the static helper (simulating catatonit on `podman stop`).
        let helper_pid = i32::try_from(child.id()).expect("pid fits i32");
        // SAFETY: `helper_pid` is our own live child process.
        unsafe {
            libc::kill(helper_pid, libc::SIGTERM);
        }
        let exit = child.wait().expect("wait static helper");
        assert_eq!(exit.code(), Some(0));
        assert_eq!(fs::read_to_string(&trap_out).unwrap().trim(), "got-sigterm");
        assert_eq!(fs::read_to_string(&status_path).unwrap().trim(), "exit 0");

        // Also verify exit 143 vs SIGTERM distinction directly in the static helper.
        let status_143 = temp.child("status-143");
        let out_143 = helper_status(Command::new(&helper).args([
            EXEC_WAIT_SUBCOMMAND,
            status_143.to_str().expect("utf8 status"),
            "--",
            "/bin/sh",
            "-c",
            "exit 143",
        ]))
        .expect("run exit 143");
        assert_eq!(out_143.code(), Some(143));
        assert_eq!(fs::read_to_string(&status_143).unwrap().trim(), "exit 143");

        let status_sig = temp.child("status-sig");
        let out_sig = helper_status(Command::new(&helper).args([
            EXEC_WAIT_SUBCOMMAND,
            status_sig.to_str().expect("utf8 status"),
            "--",
            "/bin/sh",
            "-c",
            "kill -TERM $$",
        ]))
        .expect("run sigterm");
        assert_eq!(out_sig.code(), Some(143));
        assert_eq!(fs::read_to_string(&status_sig).unwrap().trim(), "signal 15");

        // Deterministic startup-race test: block SIGTERM and queue it as
        // pending BEFORE `execve` of the static helper so SIGTERM is already
        // pending before `clone`. The helper must keep it blocked across clone
        // and child setup, then forward it to the child's process group so
        // `sleep 30` terminates immediately with `signal 15`.
        let status_race = temp.child("status-race");
        let mut race_cmd = Command::new(&helper);
        race_cmd
            .args([
                EXEC_WAIT_SUBCOMMAND,
                status_race.to_str().expect("utf8 status"),
                "--",
                "/bin/sleep",
                "30",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `sigemptyset`, `sigaddset`, `sigprocmask`, `getpid`, and
        // `kill` are all async-signal-safe per POSIX.1-2008.
        unsafe {
            race_cmd.pre_exec(|| {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGTERM);
                if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::kill(libc::getpid(), libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let race_start = Instant::now();
        let race_status = helper_status(&mut race_cmd).expect("run startup-race helper");
        assert!(
            race_start.elapsed() < Duration::from_secs(5),
            "pending startup SIGTERM was lost (took {:?})",
            race_start.elapsed()
        );
        assert_eq!(race_status.code(), Some(143));
        assert_eq!(
            fs::read_to_string(&status_race).unwrap().trim(),
            "signal 15"
        );
    }

    #[test]
    fn exec_wait_helper_distinguishes_exit_143_from_sigterm_without_shell_or_python() {
        let temp = barge::testing::TempDir::new("barged-exec-wait").expect("temp dir");
        let status_dir = temp.child("status");
        let tmp_dir = temp.child("tmp");
        fs::create_dir_all(&status_dir).expect("status dir");
        fs::create_dir_all(&tmp_dir).expect("tmp dir");

        // 1. Direct binary execution with zero shell / zero Python.
        let ok_status = status_dir.join("ok");
        let code = run_exec_wait_cli(&[
            ok_status.to_string_lossy().into_owned(),
            "--".to_string(),
            "/usr/bin/true".to_string(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read_to_string(&ok_status).unwrap().trim(), "exit 0");

        // 2. Explicit exit 143 stays `exit 143`, not `signal 15`.
        let exit143_status = status_dir.join("exit143");
        let code = run_exec_wait_cli(&[
            exit143_status.to_string_lossy().into_owned(),
            "--".to_string(),
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 143".to_string(),
        ]);
        assert_eq!(code, ExitCode::from(143));
        assert_eq!(
            fs::read_to_string(&exit143_status).unwrap().trim(),
            "exit 143"
        );

        // 3. SIGTERM writes `signal 15`.
        let sig_status = status_dir.join("sigterm");
        let code = run_exec_wait_cli(&[
            sig_status.to_string_lossy().into_owned(),
            "--".to_string(),
            "/bin/sh".to_string(),
            "-c".to_string(),
            "kill -TERM $$".to_string(),
        ]);
        assert_eq!(code, ExitCode::from(143));
        assert_eq!(fs::read_to_string(&sig_status).unwrap().trim(), "signal 15");

        // 4. Removing TMPDIR does not affect the status file outside TMPDIR.
        let rmdir_status = status_dir.join("rmdir");
        let code = run_exec_wait_cli(&[
            rmdir_status.to_string_lossy().into_owned(),
            "--".to_string(),
            "/bin/rmdir".to_string(),
            tmp_dir.to_string_lossy().into_owned(),
        ]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read_to_string(&rmdir_status).unwrap().trim(), "exit 0");
    }

    #[test]
    fn container_names_never_collide_across_phases() {
        assert_ne!(
            container_name("foo", ContainerPhase::Toolchain),
            container_name("foo-toolchain", ContainerPhase::Command),
        );
        assert_ne!(
            container_name("foo", ContainerPhase::Prepare),
            container_name("foo-prep", ContainerPhase::Command),
        );
        assert_ne!(
            container_name("foo", ContainerPhase::Command),
            container_name("foo", ContainerPhase::Toolchain),
        );
        assert_ne!(
            container_name("foo", ContainerPhase::Prepare),
            container_name("foo", ContainerPhase::Toolchain),
        );
    }

    #[test]
    fn interpret_container_exit_distinguishes_exit_143_from_sigterm_even_if_unlinked() {
        let temp = barge::testing::TempDir::new("barged-status-parse").expect("temp dir");
        let path = temp.child("status");
        let status_143 = std::os::unix::process::ExitStatusExt::from_raw(143 << 8);

        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("open status");
        fs::write(&path, "exit 143\n").expect("write exit 143");
        // Unlink the pathname before reading: parent's pre-opened handle must still read it.
        fs::remove_file(&path).expect("unlink status path");
        assert_eq!(
            interpret_container_exit(
                &mut handle,
                &path,
                status_143,
                ContainerLauncher::DirectPodman,
            ),
            RunOutcome::Exited { code: 143 }
        );

        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("open status");
        fs::write(&path, "signal 15\n").expect("write signal 15");
        assert_eq!(
            interpret_container_exit(
                &mut handle,
                &path,
                status_143,
                ContainerLauncher::DirectPodman,
            ),
            RunOutcome::Signalled { signal: 15 }
        );
        assert!(!path.exists(), "status file should be removed after read");

        // Empty status file falls back to Podman's 128+sig convention.
        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("open empty status");
        assert_eq!(
            interpret_container_exit(
                &mut handle,
                &path,
                status_143,
                ContainerLauncher::DirectPodman,
            ),
            RunOutcome::Signalled { signal: 15 }
        );
    }

    /// Fake podman for a containerized run: `run` starts a long command, `stop`
    /// fails so the fallback path is exercised, `ps` lists the
    /// container gone unless `state/stuck` is present, and every call is logged.
    fn write_run_podman(bin_dir: &Path, state: &Path) {
        write_script(
            bin_dir,
            "podman",
            &format!(
                r#"#!/bin/sh
printf 'podman %s\n' "$*" >> "{state}/calls.log"
case "$1" in
  run)
    echo "started"
    sleep 30
    ;;
  stop)
    exit 1
    ;;
  kill|rm)
    exit 0
    ;;
  ps)
    if [ -f "{state}/stuck" ]; then echo "$(echo "$*" | sed 's/.*name=\^\(.*\)\$ .*/\1/')"; fi
    exit 0
    ;;
esac
exit 0
"#,
                state = state.display()
            ),
        );
    }

    fn run_host(temp: &TempDir, bin_dir: &Path) -> HostEnv {
        HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".to_string(),
            transient_units: true,
        }
    }

    #[test]
    fn validate_image_succeeds_with_id_and_reports_build_command_when_missing() {
        let temp = barge::testing::TempDir::new("barged-validate-image").expect("temp dir");
        let bin_dir = temp.child("bin");
        fs::create_dir_all(&bin_dir).expect("create bin dir");
        transient::fakes::install(&bin_dir, &temp.child("state"));
        write_script(
            &bin_dir,
            "podman",
            r#"#!/bin/sh
if [ "$1" = "image" ] && [ "$2" = "exists" ]; then
    [ "$3" = "localhost/barge-run:fedora45" ] && exit 0 || exit 1
fi
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then
    echo "sha256:0123456789abcdef"
    exit 0
fi
exit 1
"#,
        );
        let host_env = run_host(&temp, &bin_dir);

        let ok = validate_image(&host_env, "runs.image", "localhost/barge-run:fedora45")
            .expect("present image");
        assert_eq!(ok.reference, "localhost/barge-run:fedora45");
        assert_eq!(ok.id.as_deref(), Some("sha256:0123456789abcdef"));

        let err = validate_image(&host_env, "runs.image", "localhost/barge-run:missing")
            .expect_err("missing image must fail");
        assert!(
            err.message()
                .contains("podman build -t localhost/barge-run:missing packaging/barged/run-image"),
            "missing image error should name the build command: {}",
            err.message()
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum ReapScenario {
        Cancel,
        Budget,
        UnitStillActive,
    }

    fn run_reap_scenario(scenario: ReapScenario) -> (RunOutcome, String) {
        let (label, request_id, budget) = match scenario {
            ReapScenario::Cancel => ("barged-podman-cancel", "cancel-1", Duration::from_secs(10)),
            ReapScenario::Budget => ("barged-podman-budget", "budget-1", Duration::ZERO),
            ReapScenario::UnitStillActive => {
                ("barged-podman-active", "active-1", Duration::from_secs(10))
            }
        };
        let temp = barge::testing::TempDir::new(label).expect("temp dir");
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&checkout_dir).expect("checkout dir");
        transient::fakes::install(&bin_dir, &state);
        let marker = match scenario {
            ReapScenario::UnitStillActive => "active-after-stop",
            ReapScenario::Cancel | ReapScenario::Budget => "collect-after-stop",
        };
        fs::write(state.join(marker), "").expect("scenario marker");
        write_run_podman(&bin_dir, &state);
        let host_env = run_host(&temp, &bin_dir);
        let run_env =
            legacy_run_env(&host_env, &BTreeMap::new(), &build_root, false, &[]).expect("run env");
        let helper = temp.child("barged-helper");
        let shared_cargo = temp.child("cargo-home/shared");
        let container = ContainerRun {
            image: "localhost/barge-run:fedora45",
            name: container_name(request_id, ContainerPhase::Command),
            host_env: &host_env,
            build_root: &build_root,
            storage: ContainerStorage::Legacy(&shared_cargo),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };

        let cancel_after_output = matches!(scenario, ReapScenario::Cancel);
        let cancelled = Arc::new(AtomicBool::new(matches!(
            scenario,
            ReapScenario::UnitStillActive
        )));
        let cancel_trigger = Arc::clone(&cancelled);
        let outcome = run_command(
            &checkout_dir,
            &["sleep".to_string(), "30".to_string()],
            &run_env,
            budget,
            &cancelled,
            Some(&container),
            move |_stream, bytes| {
                if cancel_after_output && String::from_utf8_lossy(&bytes).contains("started") {
                    cancel_trigger.store(true, Ordering::SeqCst);
                }
            },
        );
        let calls = fs::read_to_string(state.join("calls.log")).expect("calls");
        (outcome, calls)
    }

    #[test]
    fn cancel_preserves_outcome_after_collection_and_checks_cleanup() {
        let (outcome, calls) = run_reap_scenario(ReapScenario::Cancel);
        assert_eq!(outcome, RunOutcome::Cancelled);
        assert!(
            calls.contains("systemctl --user stop barge-run-cmd-cancel-1"),
            "cancel must stop its unit: {calls}"
        );
        assert!(
            calls.contains("systemctl --user is-active --quiet barge-run-cmd-cancel-1"),
            "cancel must verify the unit after stopping it: {calls}"
        );
        assert!(
            calls.contains("ps --all --filter name=^barge-run-cmd-cancel-1$"),
            "cancel must verify the container is gone: {calls}"
        );
    }

    #[test]
    fn budget_expiry_preserves_outcome_after_collection_and_checks_cleanup() {
        let (outcome, calls) = run_reap_scenario(ReapScenario::Budget);
        assert_eq!(outcome, RunOutcome::BudgetExpired);
        assert!(
            calls.contains("systemctl --user is-active --quiet barge-run-cmd-budget-1"),
            "budget expiry must verify the unit after stopping it: {calls}"
        );
        assert!(
            calls.contains("ps --all --filter name=^barge-run-cmd-budget-1$"),
            "budget expiry must verify the container is gone: {calls}"
        );
    }

    #[test]
    fn cancel_reports_infrastructure_if_the_unit_remains_active() {
        let (outcome, calls) = run_reap_scenario(ReapScenario::UnitStillActive);
        match outcome {
            RunOutcome::Infrastructure { reason, .. } => {
                assert!(
                    reason.contains("still active"),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected infrastructure failure, got {other:?}"),
        }
        assert!(
            calls.contains("systemctl --user is-active --quiet barge-run-cmd-active-1"),
            "cancel must query the unit before reporting its outcome: {calls}"
        );
    }

    #[test]
    fn cancel_before_the_unit_registers_still_stops_it_once_it_starts() {
        let temp = barge::testing::TempDir::new("barged-podman-late").expect("temp dir");
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&checkout_dir).expect("checkout dir");
        transient::fakes::install(&bin_dir, &state);
        // The unit registers a second late, after the cancel has already been asked for.
        fs::write(state.join("register-delay"), "").expect("delay marker");
        write_run_podman(&bin_dir, &state);
        let host_env = run_host(&temp, &bin_dir);
        let run_env =
            legacy_run_env(&host_env, &BTreeMap::new(), &build_root, false, &[]).expect("run env");
        let helper = temp.child("barged-helper");
        let shared_cargo = temp.child("cargo-home/shared");
        let container = ContainerRun {
            image: "localhost/barge-run:fedora45",
            name: container_name("late-1", ContainerPhase::Command),
            host_env: &host_env,
            build_root: &build_root,
            storage: ContainerStorage::Legacy(&shared_cargo),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };

        let cancelled = Arc::new(AtomicBool::new(true));
        let outcome = run_command(
            &checkout_dir,
            &["sleep".to_string(), "30".to_string()],
            &run_env,
            Duration::from_secs(10),
            &cancelled,
            Some(&container),
            |_stream, _bytes| {},
        );
        assert_eq!(outcome, RunOutcome::Cancelled);

        // The command was started after the cancel and then stopped: its pid is gone.
        let pid = fs::read_to_string(state.join("units/barge-run-cmd-late-1.pid"))
            .expect("the unit registered once the delay passed");
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .status()
            .expect("kill -0")
            .success();
        assert!(!alive, "the late unit must be stopped with the run");
    }

    #[test]
    fn cancel_reports_infrastructure_when_the_container_cannot_be_verified_gone() {
        let temp = barge::testing::TempDir::new("barged-podman-stuck").expect("temp dir");
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&checkout_dir).expect("checkout dir");
        transient::fakes::install(&bin_dir, &state);
        write_run_podman(&bin_dir, &state);
        fs::write(state.join("stuck"), "").expect("stuck marker");
        let host_env = run_host(&temp, &bin_dir);
        let run_env =
            legacy_run_env(&host_env, &BTreeMap::new(), &build_root, false, &[]).expect("run env");
        let helper = temp.child("barged-helper");
        let shared_cargo = temp.child("cargo-home/shared");
        let container = ContainerRun {
            image: "localhost/barge-run:fedora45",
            name: container_name("stuck-1", ContainerPhase::Command),
            host_env: &host_env,
            build_root: &build_root,
            storage: ContainerStorage::Legacy(&shared_cargo),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };

        let cancelled = Arc::new(AtomicBool::new(true));
        let outcome = run_command(
            &checkout_dir,
            &["sleep".to_string(), "30".to_string()],
            &run_env,
            Duration::from_secs(10),
            &cancelled,
            Some(&container),
            |_stream, _bytes| {},
        );
        match outcome {
            RunOutcome::Infrastructure { reason, .. } => assert!(
                reason.contains("still exists"),
                "an unverified container must be reported: {reason}"
            ),
            other => panic!("expected infrastructure failure, got {other:?}"),
        }
    }

    #[cfg(has_static_exec_helper)]
    #[test]
    fn static_exec_helper_git_credential_relays_get_and_ignores_store() {
        use crate::runs::git_credentials::{
            default_audit_logger, PhaseSecrets, GIT_CREDENTIAL_SUBCOMMAND,
        };
        use barge::run::RunPhase;
        use barge_machine::{ResolvedSecret, SecretPresentation};
        use zeroize::Zeroizing;

        let temp = barge::testing::TempDir::new("barged-static-git-cred").expect("temp dir");
        let helper = stage_static_helper(temp.path());

        let build_root = temp.folder("build").expect("build dir");
        let sentinel = "ghp_STATIC_HELPER_SECRET_777";
        let secret = ResolvedSecret {
            name: "praxis".to_string(),
            phases: vec![RunPhase::Prepare],
            present: SecretPresentation::Git {
                host: "github.com".to_string(),
                paths: vec!["inflatable-cookie/praxis".to_string()],
            },
            value: Zeroizing::new(sentinel.to_string()),
        };
        let phase_secrets = PhaseSecrets::prepare(
            "static-cred-1",
            RunPhase::Prepare,
            &[secret],
            None,
            &build_root,
            None,
            default_audit_logger(),
        )
        .expect("start cred server");
        let sock_path = phase_secrets.cred_socket().expect("cred socket");

        let mut get_ok = helper_spawn(
            Command::new(&helper)
                .args([
                    GIT_CREDENTIAL_SUBCOMMAND,
                    sock_path.to_str().expect("utf8 sock"),
                    "get",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .expect("spawn static helper get");
        get_ok
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(b"protocol=https\nhost=github.com\npath=inflatable-cookie/praxis.git\n\n")
            .expect("write stdin");
        let out_ok = get_ok.wait_with_output().expect("wait static get");
        assert!(out_ok.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out_ok.stdout),
            format!("username=x-access-token\npassword={sentinel}\n")
        );

        let mut get_denied = helper_spawn(
            Command::new(&helper)
                .args([
                    GIT_CREDENTIAL_SUBCOMMAND,
                    sock_path.to_str().expect("utf8 sock"),
                    "get",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .expect("spawn static helper denied");
        get_denied
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(b"protocol=https\nhost=github.com\npath=inflatable-cookie/unlisted.git\n\n")
            .expect("write stdin");
        let out_denied = get_denied.wait_with_output().expect("wait static denied");
        assert!(out_denied.status.success());
        assert_eq!(String::from_utf8_lossy(&out_denied.stdout), "quit=1\n");

        let store_status = helper_status(
            Command::new(&helper)
                .args([
                    GIT_CREDENTIAL_SUBCOMMAND,
                    sock_path.to_str().expect("utf8 sock"),
                    "store",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped()),
        )
        .expect("spawn static helper store");
        assert!(store_status.success());
    }

    /// Direct podman (no unit manager). `run` records its client pid and runs a
    /// long command. `stop` fails, so only the kill-and-remove fallback can end
    /// the client, as with a container that outlives a failed stop.
    fn write_direct_podman(bin_dir: &Path, state: &Path) {
        write_script(
            bin_dir,
            "podman",
            &format!(
                r#"#!/bin/sh
printf 'podman %s\n' "$*" >> "{state}/calls.log"
case "$1" in
  run)
    echo $$ > "{state}/run.pid"
    echo "started"
    sleep 30
    ;;
  stop)
    exit 1
    ;;
  kill|rm)
    if [ -f "{state}/run.pid" ]; then kill -TERM "$(cat "{state}/run.pid")" 2>/dev/null; fi
    exit 0
    ;;
  ps)
    exit 0
    ;;
esac
exit 0
"#,
                state = state.display()
            ),
        );
    }

    #[test]
    fn cancel_on_direct_podman_kills_and_removes_when_stop_fails() {
        let temp = barge::testing::TempDir::new("barged-direct-cancel").expect("temp dir");
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&state).expect("state dir");
        fs::create_dir_all(&checkout_dir).expect("checkout dir");
        write_direct_podman(&bin_dir, &state);
        let host_env = HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".to_string(),
            transient_units: false,
        };
        let run_env =
            legacy_run_env(&host_env, &BTreeMap::new(), &build_root, false, &[]).expect("run env");
        let helper = temp.child("barged-helper");
        let shared_cargo = temp.child("cargo-home/shared");
        let container = ContainerRun {
            image: "localhost/barge-run:fedora45",
            name: container_name("direct-1", ContainerPhase::Command),
            host_env: &host_env,
            build_root: &build_root,
            storage: ContainerStorage::Legacy(&shared_cargo),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancelled);
        let outcome = run_command(
            &checkout_dir,
            &["sleep".to_string(), "30".to_string()],
            &run_env,
            Duration::from_secs(60),
            &cancelled,
            Some(&container),
            move |_stream, bytes| {
                if String::from_utf8_lossy(&bytes).contains("started") {
                    trigger.store(true, Ordering::SeqCst);
                }
            },
        );
        assert_eq!(
            outcome,
            RunOutcome::Cancelled,
            "a failed stop must fall back to kill and removal, not wait out the deadline"
        );

        let calls = fs::read_to_string(state.join("calls.log")).expect("calls");
        assert!(
            calls.contains("kill barge-run-cmd-direct-1")
                && calls.contains("rm --force barge-run-cmd-direct-1"),
            "the fallback must kill and remove the container: {calls}"
        );
        let pid = fs::read_to_string(state.join("run.pid")).expect("run pid");
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .status()
            .expect("kill -0")
            .success();
        assert!(!alive, "the podman client must be gone after cancel");
    }

    #[test]
    fn a_status_less_exit_is_an_infrastructure_failure_not_the_commands_exit_code() {
        // The launcher exited 1 without the helper ever writing a status: the
        // run must not report that as the command's exit code.
        let temp = barge::testing::TempDir::new("barged-status-less").expect("temp dir");
        let path = temp.child("status");
        fs::write(&path, "").expect("empty status");
        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open status");
        let status_1 = std::os::unix::process::ExitStatusExt::from_raw(1 << 8);
        match interpret_container_exit(
            &mut handle,
            &path,
            status_1,
            ContainerLauncher::DirectPodman,
        ) {
            RunOutcome::Infrastructure { reason, .. } => {
                assert!(reason.contains("without reporting its status"), "{reason}");
            }
            other => panic!("expected infrastructure, got {other:?}"),
        }
    }

    #[test]
    fn a_transient_unit_without_a_command_status_is_an_infrastructure_failure() {
        let temp = barge::testing::TempDir::new("barged-transient-status-less").expect("temp dir");
        let path = temp.child("status");
        fs::write(&path, "").expect("empty status");
        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open status");
        let status_143 = std::os::unix::process::ExitStatusExt::from_raw(143 << 8);
        match interpret_container_exit(
            &mut handle,
            &path,
            status_143,
            ContainerLauncher::TransientSystemdUnit,
        ) {
            RunOutcome::Infrastructure { reason, .. } => assert!(
                reason.contains("without a valid command status report"),
                "unexpected-unit disappearance should be clear: {reason}"
            ),
            other => panic!("expected infrastructure, got {other:?}"),
        }
    }

    #[test]
    fn podman_run_args_use_work_dir_while_mounting_checkout_root() {
        use barge::{Barge, FakeOs, VolumeRegistration};

        let temp = TempDir::new("barged-podman-cwd").expect("temp dir");
        let volume = temp.child("volume");
        let build_root = temp.child("build");
        let checkout_dir = build_root.join("checkout");
        let work_dir = checkout_dir.join("crates/app");
        for path in [&volume, &work_dir] {
            fs::create_dir_all(path).unwrap();
        }
        let os = Arc::new(FakeOs::with_volume(
            &volume,
            "11111111-2222-3333-4444-555555555555",
            50 << 30,
        ));
        let barge =
            Barge::open_with(temp.child("state"), os, Arc::new(barge::SystemClock::new())).unwrap();
        barge
            .register_volume(
                VolumeRegistration::new("Builds", &volume)
                    .reserve_bytes(1 << 30)
                    .floor_bytes(64 << 20),
            )
            .unwrap();
        let places = RunPlaces::create(&barge, "Builds", &build_root)
            .unwrap_or_else(|error| panic!("{}", error.reason));
        let host = host_env(&temp);
        let helper = temp.child("helper");
        let status = temp.child("status");
        let container = ContainerRun {
            image: "image",
            name: "test-cwd".into(),
            host_env: &host,
            build_root: &build_root,
            storage: ContainerStorage::Generic(&places, &[]),
            offline: false,
            mirror_dir: None,
            extra_mirror_dirs: &[],
            exec_helper: &helper,
            cred_socket: None,
            secrets_dir: None,
            private: &PrivatePaths::default(),
        };
        let invocation = build_podman_run_args(
            &container,
            &helper,
            &status,
            &checkout_dir,
            &work_dir,
            &["pwd".into()],
            &BTreeMap::new(),
        )
        .unwrap();
        let args: Vec<String> = invocation
            .arguments()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        let workdir_pos = args.iter().position(|a| a == "--workdir").unwrap();
        assert_eq!(args[workdir_pos + 1], work_dir.to_string_lossy());
        assert!(
            args.windows(2).any(|pair| {
                pair == [
                    "--volume",
                    &format!("{}:{}", checkout_dir.display(), checkout_dir.display()),
                ]
            }),
            "expected checkout root to be mounted, got {args:?}"
        );
    }

    /// Run `argv` as a native command under `unit` and return its outcome and stdout.
    #[cfg(has_static_exec_helper)]
    fn run_native_unit(
        unit: &NativeUnit<'_>,
        env: &BTreeMap<String, String>,
        argv: &[String],
        budget: Duration,
        cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (RunOutcome, Vec<u8>) {
        let stdout = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&stdout);
        let outcome = run_command_with_redaction(
            unit.build_root,
            unit.build_root,
            argv,
            env,
            crate::runs::RunBudget::start(&crate::SystemClock, budget),
            cancelled,
            None,
            Some(unit),
            None,
            None,
            move |stream, bytes| {
                if matches!(stream, barge_machine::RunOutputStream::Stdout) {
                    sink.lock().unwrap().extend(bytes);
                }
            },
        );
        let captured = stdout.lock().unwrap().clone();
        (outcome, captured)
    }

    /// The host, build root and fake state for a native unit over the fake
    /// `systemd-run` and `systemctl`.
    #[cfg(has_static_exec_helper)]
    fn native_unit_fixture(temp: &TempDir) -> (HostEnv, PathBuf, PathBuf) {
        let bin_dir = temp.folder("bin").expect("bin dir");
        let state = temp.child("state");
        transient::fakes::install(&bin_dir, &state);
        let build_root = temp.child("build");
        fs::create_dir_all(&build_root).expect("build root");
        (run_host(temp, &bin_dir), build_root, state)
    }

    #[cfg(has_static_exec_helper)]
    #[test]
    fn native_unit_run_returns_the_command_status_and_output() {
        let temp = TempDir::new("barged-native-unit-status").expect("temp dir");
        let (host_env, build_root, _state) = native_unit_fixture(&temp);
        let helper = stage_static_helper(&temp.folder("helpers").expect("helpers"));
        let private = PrivatePaths::default();
        let runtime = temp.child("runtime");
        let registry = temp.child("registry");
        let name = "barge-run-cmd-native-status".to_string();
        let unit = NativeUnit {
            host_env: &host_env,
            name: name.clone(),
            runtime_dir: &runtime,
            registry_dir: &registry,
            private: &private,
            extra_hidden: Vec::new(),
            read_only_paths: Vec::new(),
            build_root: &build_root,
            exec_helper: &helper,
            landlock: crate::runs::landlock::LandlockPolicy::empty(),
        };
        let env = BTreeMap::from([(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", host_env.path.split(':').next().unwrap()),
        )]);
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf out; exit 23".to_string(),
        ];
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let (outcome, stdout) =
            run_native_unit(&unit, &env, &argv, Duration::from_secs(20), &cancelled);

        if crate::runs::landlock::supported() {
            assert_eq!(outcome, RunOutcome::Exited { code: 23 });
            assert_eq!(stdout, b"out");
        } else {
            // Below Landlock ABI 9 the helper refuses before exec. An
            // older ABI yields EOPNOTSUPP (95); a kernel without or
            // blocking the syscall yields that syscall's own errno.
            let abi = crate::runs::landlock::abi_version();
            assert!(
                matches!(&outcome, RunOutcome::Infrastructure { reason, .. }
                    if reason.contains("errno") && (abi < 0 || reason.contains("95"))),
                "expected the ABI refusal, got {outcome:?} (ABI {abi})"
            );
            assert!(stdout.is_empty());
        }
        assert!(
            !container_status_path(&build_root, &name).exists(),
            "the status file is removed once read"
        );
    }

    #[cfg(has_static_exec_helper)]
    #[test]
    fn native_unit_cancel_stops_the_unit_before_reporting_cancelled() {
        if !crate::runs::landlock::supported() {
            eprintln!("skipped: this kernel has no Landlock ABI 9 for the native layer");
            return;
        }
        let temp = TempDir::new("barged-native-unit-cancel").expect("temp dir");
        let (host_env, build_root, state) = native_unit_fixture(&temp);
        let helper = stage_static_helper(&temp.folder("helpers").expect("helpers"));
        let private = PrivatePaths::default();
        let runtime = temp.child("runtime");
        let registry = temp.child("registry");
        let name = "barge-run-cmd-native-cancel".to_string();
        let unit = NativeUnit {
            host_env: &host_env,
            name: name.clone(),
            runtime_dir: &runtime,
            registry_dir: &registry,
            private: &private,
            extra_hidden: Vec::new(),
            read_only_paths: Vec::new(),
            build_root: &build_root,
            exec_helper: &helper,
            landlock: crate::runs::landlock::LandlockPolicy::empty(),
        };
        let env = BTreeMap::from([(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", host_env.path.split(':').next().unwrap()),
        )]);
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "sleep 30".to_string(),
        ];
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&cancelled);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let (outcome, _) = run_native_unit(&unit, &env, &argv, Duration::from_secs(30), &cancelled);
        canceller.join().expect("canceller");

        assert_eq!(outcome, RunOutcome::Cancelled);
        let calls = fs::read_to_string(state.join("calls.log")).expect("fake calls");
        assert!(
            calls.contains(&format!("systemctl --user stop {name}")),
            "the unit must be stopped: {calls}"
        );
        assert_eq!(transient::unit_active(&host_env, &name), Ok(false));
    }

    /// A native service under the unit becomes ready once its workload listens,
    /// and cancelling it stops the unit. Its readiness check finds the listener
    /// through the group the helper reports, not through the unit's client.
    #[cfg(has_static_exec_helper)]
    #[test]
    fn native_unit_service_is_ready_once_its_workload_listens() {
        let temp = TempDir::new("barged-native-unit-service").expect("temp dir");
        let (host_env, build_root, _state) = native_unit_fixture(&temp);
        let runtime = temp.child("runtime");
        assert_native_service_ready(
            &temp,
            &host_env,
            &build_root,
            &runtime,
            "barge-run-cmd-native-service",
        );
    }

    /// Readiness of a native service on a real user manager. Run on a host with
    /// a user manager, as the probe table is:
    /// `BARGE_ISOLATION_HOST_TEST=1 oxide test -p barged native_unit_service_on_a_real_user_manager -- --ignored --nocapture`.
    #[cfg(has_static_exec_helper)]
    #[test]
    #[ignore = "needs a user manager; run on hadron with BARGE_ISOLATION_HOST_TEST=1"]
    fn native_unit_service_on_a_real_user_manager() {
        if std::env::var_os("BARGE_ISOLATION_HOST_TEST").is_none() {
            eprintln!("skipped: set BARGE_ISOLATION_HOST_TEST=1 on a host with a user manager");
            return;
        }
        let temp = TempDir::new("barged-native-unit-real").expect("temp dir");
        let build_root = temp.folder("build").expect("build root");
        let host_env = HostEnv {
            home: temp.child("home"),
            path: "/usr/bin:/bin".into(),
            user: std::env::var("USER").unwrap_or_else(|_| "tester".into()),
            transient_units: true,
        };
        let runtime = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR from the user manager"),
        );
        assert_native_service_ready(
            &temp,
            &host_env,
            &build_root,
            &runtime,
            "barge-run-cmd-real-service",
        );
    }

    /// Run a native service through the unit `runtime` names. Returns the outcome
    /// and whether the service reported ready. A service that is still running
    /// once it reports ready is cancelled, and one that ends first ends the run.
    #[cfg(has_static_exec_helper)]
    fn run_native_service(
        temp: &TempDir,
        host_env: &HostEnv,
        build_root: &Path,
        runtime: &Path,
        name: &str,
        argv: &[String],
    ) -> (RunOutcome, bool) {
        use barge_machine::{ServicePhase, ServicePort};

        use crate::runs::registry::RunHandle;
        use crate::runs::service::Service;

        let helper = stage_static_helper(&temp.folder("helpers").expect("helpers"));
        let private = PrivatePaths::default();
        let registry = temp.child("registry");
        let unit = NativeUnit {
            host_env,
            name: name.to_string(),
            runtime_dir: runtime,
            registry_dir: &registry,
            private: &private,
            extra_hidden: Vec::new(),
            read_only_paths: Vec::new(),
            build_root,
            exec_helper: &helper,
            landlock: crate::runs::landlock::LandlockPolicy::empty(),
        };
        let env = BTreeMap::from([(
            "PATH".to_string(),
            format!("{}:/usr/bin:/bin", host_env.path.split(':').next().unwrap()),
        )]);
        let service = Service::new(
            "native-service".to_owned(),
            None,
            vec![ServicePort {
                name: "http".to_owned(),
                port: 8080,
            }],
            &crate::SystemClock,
            Duration::from_secs(60),
            1,
        )
        .expect("service");
        let handle = std::sync::Arc::new(RunHandle::new(String::new(), Some((0, service))));
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        thread::scope(|scope| {
            let runner = scope.spawn(|| {
                run_command_with_redaction(
                    build_root,
                    build_root,
                    argv,
                    &env,
                    crate::runs::RunBudget::start(&crate::SystemClock, Duration::from_secs(60)),
                    &cancelled,
                    None,
                    Some(&unit),
                    None,
                    Some((handle.service().expect("service"), &*handle)),
                    |_, _| {},
                )
            });
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut ready = false;
            while Instant::now() < deadline && !runner.is_finished() {
                if handle
                    .service()
                    .expect("service")
                    .status(None, Instant::now())
                    .phase
                    == ServicePhase::Running
                {
                    ready = true;
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
            (runner.join().expect("runner"), ready)
        })
    }

    /// A service that listens on its port reports ready through the unit, and
    /// cancelling it stops the unit.
    #[cfg(has_static_exec_helper)]
    fn assert_native_service_ready(
        temp: &TempDir,
        host_env: &HostEnv,
        build_root: &Path,
        runtime: &Path,
        name: &str,
    ) {
        if !crate::runs::landlock::supported() {
            eprintln!("skipped: this kernel has no Landlock ABI 9 for the native layer");
            return;
        }
        if !Path::new("/usr/bin/python3").exists() {
            eprintln!("skipping native unit service test: /usr/bin/python3 is not installed");
            return;
        }
        let argv = vec![
            "/usr/bin/python3".to_string(),
            "-c".to_string(),
            "import os,socket,time\ns=socket.socket()\ns.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\ntime.sleep(60)".to_string(),
        ];
        let (outcome, ready) = run_native_service(temp, host_env, build_root, runtime, name, &argv);
        assert!(
            ready,
            "the service must become ready once its workload listens"
        );
        assert_eq!(outcome, RunOutcome::Cancelled);
        // A stopped unit is collected, so the user manager may report it missing.
        assert!(matches!(
            transient::unit_active(host_env, name),
            Ok(false) | Err(transient::UnitActiveError::Missing { .. })
        ));
    }

    /// A service that ends before it listens is an infrastructure failure through
    /// the unit, as it is for a direct service, not a successful exit.
    #[cfg(has_static_exec_helper)]
    #[test]
    fn native_unit_service_that_exits_before_listening_is_an_infrastructure_failure() {
        let temp = TempDir::new("barged-native-unit-early-exit").expect("temp dir");
        let (host_env, build_root, _state) = native_unit_fixture(&temp);
        let runtime = temp.child("runtime");
        let name = "barge-run-cmd-native-early-exit";
        let argv = vec!["/bin/true".to_string()];
        let (outcome, ready) =
            run_native_service(&temp, &host_env, &build_root, &runtime, name, &argv);
        assert!(!ready, "a service that exits never reports ready");
        match outcome {
            RunOutcome::Infrastructure { reason, .. } => {
                if crate::runs::landlock::supported() {
                    assert!(reason.contains("before owning listener"), "{reason}");
                } else {
                    // Below Landlock ABI 9 the helper refuses before exec:
                    // still an infrastructure failure, with the ABI reason
                    // (EOPNOTSUPP on older ABIs, the probe errno otherwise).
                    let abi = crate::runs::landlock::abi_version();
                    assert!(
                        reason.contains("errno") && (abi < 0 || reason.contains("95")),
                        "{reason} (ABI {abi})"
                    );
                }
            }
            other => panic!("expected an infrastructure failure, got {other:?}"),
        }
        assert!(matches!(
            transient::unit_active(&host_env, name),
            Ok(false) | Err(transient::UnitActiveError::Missing { .. })
        ));
    }

    /// The helper names the workload's process group while the command runs, and
    /// the group is the workload's own, so barged can inspect its listeners.
    #[cfg(has_static_exec_helper)]
    #[test]
    fn helper_reports_the_workload_group_while_it_runs() {
        let temp = TempDir::new("barged-exec-helper-started").expect("temp dir");
        let helper = stage_static_helper(&temp.folder("helpers").expect("helpers"));
        let status = temp.child("status");
        // Another test's fork can briefly hold the staged helper open for writing.
        let mut child = (0..50)
            .find_map(|_| {
                let spawned = std::process::Command::new(&helper)
                    .arg(EXEC_WAIT_SUBCOMMAND)
                    .arg(&status)
                    .args(["--", "/bin/sh", "-c", "sleep 1"])
                    .spawn();
                match spawned {
                    Err(error) if error.raw_os_error() == Some(26) => {
                        thread::sleep(Duration::from_millis(20));
                        None
                    }
                    other => Some(other.expect("spawn helper")),
                }
            })
            .expect("the helper spawns once the staging write closes");

        let deadline = Instant::now() + Duration::from_secs(10);
        let reported = loop {
            let text = fs::read_to_string(&status).unwrap_or_default();
            if let Some(pid) = text.trim().strip_prefix("started ") {
                break pid.parse::<i32>().expect("a pid");
            }
            assert!(Instant::now() < deadline, "no started report: {text:?}");
            thread::sleep(Duration::from_millis(20));
        };
        // SAFETY: `getpgid` takes a pid and only reads that process's group id.
        assert_eq!(unsafe { libc::getpgid(reported) }, reported);
        assert!(child.wait().expect("helper exit").success());
        assert_eq!(fs::read_to_string(&status).unwrap().trim(), "exit 0");
    }
}
