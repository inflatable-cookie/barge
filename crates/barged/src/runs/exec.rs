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
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{RunOutcome, RunStage, RunVersion};
use barge_containers::{BindMount, ContainerSpec, Engine, Invocation, Network, Podman, Running};
use barge_machine::{RunImage, RunOutputStream};

use crate::runs::git_credentials::SecretRedactor;
use crate::runs::places::{RunPlaces, PLACE_VARS};
use crate::runs::transient;
use crate::runs::{RunBudget, RunWait};
use crate::{Error, Result, SystemClock};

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

/// Execute `<status-path> [--read-env] -- <program> [args...]` directly and
/// write the child's exact exit code or signal into the status file.
pub fn run_exec_wait_cli(arguments: &[String]) -> ExitCode {
    let Some((status_path, rest)) = arguments.split_first() else {
        return ExitCode::from(127);
    };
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
    // both the command and its descendants.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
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
const CARGO_SHARED_LOCK_FILES: &[&str] =
    &[".package-cache", ".package-cache-mutate", ".global-cache"];

/// Ensure `~/.cargo/registry`, `~/.cargo/git`, and Cargo's cache lock files
/// exist when `~/.cargo` exists on the host so concurrent container slots and
/// host Cargo always bind-mount and lock the same inodes.
pub(crate) fn ensure_cargo_cache_dirs(home: &Path) {
    let cargo_home = home.join(".cargo");
    if cargo_home.is_dir() {
        for sub in ["registry", "git"] {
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
    #[cfg(has_static_exec_helper)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = container_status_dir(container.build_root);
        fs::create_dir_all(&dir).map_err(|error| {
            Error::new(format!(
                "cannot create container status dir {}: {error}",
                dir.display()
            ))
        })?;
        let helper_path = dir.join("exec-helper");
        if fs::read(&helper_path).is_ok_and(|bytes| bytes == STATIC_EXEC_HELPER) {
            return Ok(helper_path);
        }
        let tmp_path = dir.join(format!("exec-helper.{}.tmp", container.name));
        fs::write(&tmp_path, STATIC_EXEC_HELPER).map_err(|error| {
            Error::new(format!(
                "cannot write static exec helper {}: {error}",
                tmp_path.display()
            ))
        })?;
        let mut perms = fs::metadata(&tmp_path)
            .map_err(|error| {
                Error::new(format!(
                    "cannot stat static exec helper {}: {error}",
                    tmp_path.display()
                ))
            })?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tmp_path, perms).map_err(|error| {
            Error::new(format!(
                "cannot chmod static exec helper {}: {error}",
                tmp_path.display()
            ))
        })?;
        fs::rename(&tmp_path, &helper_path).map_err(|error| {
            let _ = fs::remove_file(&tmp_path);
            Error::new(format!(
                "cannot install static exec helper {}: {error}",
                helper_path.display()
            ))
        })?;
        Ok(helper_path)
    }
    #[cfg(not(has_static_exec_helper))]
    {
        Ok(container.exec_helper.to_path_buf())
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
fn stage_helper_env(env: &BTreeMap<String, String>) -> std::io::Result<File> {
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
        for sub in ["registry", "git"] {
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
                push_volume_mount(mounts, &target, false);
            }
        }
    }

    let rustup_home = home.join(".rustup");
    if rustup_home.exists() {
        push_volume_mount(mounts, &rustup_home, false);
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
        // Direct runs have no unit to stop, so the kill and removal are retried
        // about once a second until the client exits or the deadline passes.
        if !host.transient_units && round.is_multiple_of(10) {
            let _ = engine.kill(name);
            let _ = engine.remove(name);
        }
        thread::sleep(REAP_POLL);
    }
    match transient::unit_active(host, name) {
        Ok(false) => {}
        Ok(true) => return Err(format!("run unit {name} is still active after it ended")),
        Err(transient::UnitActiveError::Missing { .. })
            if stop_expectation == StopExpectation::Expected => {}
        Err(error) => return Err(error.to_string()),
    }
    transient::remove_container(host, name)
}

/// Environment variables owned by the executor; callers cannot override them.
const RESERVED_ENV_VARS: &[&str] = &["TMPDIR", "TMP", "TEMP", "HOME", "PATH", "USER"];
const LEGACY_TARGET_VAR: &str = "CARGO_TARGET_DIR";

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERM_GRACE: Duration = Duration::from_millis(500);
const POST_KILL_JOIN_GRACE: Duration = Duration::from_millis(500);
const OUTPUT_CHUNK_BYTES: usize = 4096;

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

    if places.is_none() && git_https_rewrite {
        env.insert(
            "CARGO_NET_GIT_FETCH_WITH_CLI".to_string(),
            "true".to_string(),
        );
        append_git_https_rewrites(&mut env, git_https_rewrite_hosts)?;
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
pub(super) fn check_toolchain(
    checkout_dir: &Path,
    work_dir: &Path,
    command: &[String],
    env: &BTreeMap<String, String>,
    budget: RunBudget<'_>,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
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

/// Spawn `argv` (no shell) in its own process group (or inside the configured
/// podman container), stream stdout/stderr via `on_output`, and enforce
/// `budget` and `cancelled` both while the leader is running and while any
/// descendant in the process group holds stdout/stderr open.
pub(crate) fn run_command<F>(
    checkout_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: Duration,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    on_output: F,
) -> RunOutcome
where
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    run_command_with_redaction(
        checkout_dir,
        checkout_dir,
        argv,
        env,
        RunBudget::start(&SystemClock, budget),
        cancelled,
        container,
        None,
        None,
        on_output,
    )
}

/// Like [`run_command`], setting the working directory to `work_dir` (inside
/// `checkout_dir`) and redacting any registered secret values across pipe read
/// boundaries from stdout, stderr and infrastructure failure messages.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_command_with_redaction<F>(
    checkout_dir: &Path,
    work_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: RunBudget<'_>,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    redactor: Option<SecretRedactor>,
    service: Option<(&super::service::Service, &super::registry::RunHandle)>,
    on_output: F,
) -> RunOutcome
where
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    let outcome = run_command_inner(
        checkout_dir,
        work_dir,
        argv,
        env,
        budget,
        cancelled,
        container,
        redactor.clone(),
        service,
        on_output,
    );
    match (outcome, redactor) {
        (RunOutcome::Infrastructure { stage, reason }, Some(redactor)) => {
            RunOutcome::Infrastructure {
                stage,
                reason: redactor.redact_str(&reason),
            }
        }
        (outcome, _) => outcome,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_command_inner<F>(
    checkout_dir: &Path,
    work_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: RunBudget<'_>,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    redactor: Option<SecretRedactor>,
    service: Option<(&super::service::Service, &super::registry::RunHandle)>,
    on_output: F,
) -> RunOutcome
where
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    let Some((program, args)) = argv.split_first() else {
        return RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason: "command argv must not be empty".to_string(),
        };
    };

    // Invocation also enforces a wall-clock deadline. With a manual clock, the
    // run's budget checks own expiry and the invocation must stay live until then.
    let transport_timeout = |grace| {
        if budget.clock.uses_realtime_run_watchdog() {
            budget.limit.saturating_add(grace)
        } else {
            Duration::MAX
        }
    };
    let container_ports = service.map(|(service, _)| service.container_ports());
    let mut host_ports = None;
    let (mut status_channel, invocation, spawn_label) = match container {
        Some(spec) => {
            let dir = container_status_dir(spec.build_root);
            if let Err(error) = fs::create_dir_all(&dir) {
                return RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!(
                        "cannot create container status dir {}: {error}",
                        dir.display()
                    ),
                };
            }
            let status_path = container_status_path(spec.build_root, &spec.name);
            let _ = fs::remove_file(&status_path);
            let status_file = match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&status_path)
            {
                Ok(file) => file,
                Err(error) => {
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: format!(
                            "cannot open container status file {}: {error}",
                            status_path.display()
                        ),
                    };
                }
            };
            let helper_path = match prepare_exec_helper(spec) {
                Ok(path) => path,
                Err(error) => {
                    let _ = fs::remove_file(&status_path);
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: error.to_string(),
                    };
                }
            };
            let prepared = build_container_spec(
                spec,
                &helper_path,
                &status_path,
                checkout_dir,
                work_dir,
                argv,
                env,
            )
            .and_then(|(mut container, helper_env)| {
                let engine = transient::engine(spec.host_env);
                if let Some(ports) = &container_ports {
                    container.network = Network::Default;
                    let input = (!helper_env.is_empty())
                        .then(|| stage_helper_env(&helper_env))
                        .transpose()
                        .map_err(|error| {
                            Error::new(format!("cannot stage helper environment: {error}"))
                        })?;
                    return engine
                        .run_service(&container, ports, input)
                        .map_err(|error| Error::new(error.to_string()));
                }
                // Barged stops and verifies the container before killing its client.
                let timeout = transport_timeout(REAP_TIMEOUT);
                if helper_env.is_empty() {
                    engine.run(&container, timeout)
                } else {
                    let input = stage_helper_env(&helper_env).map_err(|error| {
                        Error::new(format!("cannot stage helper environment: {error}"))
                    })?;
                    engine.run_with_input(&container, timeout, input)
                }
                .map_err(|error| Error::new(error.to_string()))
            });
            let invocation = match prepared {
                Ok(invocation) => invocation,
                Err(error) => {
                    let _ = fs::remove_file(&status_path);
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: error.to_string(),
                    };
                }
            };
            (Some((status_file, status_path)), invocation, "podman")
        }
        None => {
            let mut cmd = Command::new(program);
            cmd.args(args).current_dir(work_dir).env_clear().envs(env);
            if let Some((service, _)) = service {
                let mut port_env = BTreeMap::new();
                host_ports = match service.reserve_host_ports(&mut port_env) {
                    Ok(ports) => Some(ports),
                    Err(error) => {
                        return RunOutcome::Infrastructure {
                            stage: RunStage::Running,
                            reason: format!("cannot allocate loopback service ports: {error}"),
                        }
                    }
                };
                cmd.envs(port_env);
            }
            (
                None,
                Invocation::new(cmd, "run command", transport_timeout(TERM_GRACE)),
                program.as_str(),
            )
        }
    };

    if service.is_some() && cancelled.load(Ordering::SeqCst) {
        if let Some((_, path)) = &status_channel {
            let _ = fs::remove_file(path);
        }
        return RunOutcome::Cancelled;
    }
    let host_addresses = host_ports.map(super::service::HostPorts::release);
    let mut child = match invocation.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some((_, path)) = &status_channel {
                let _ = fs::remove_file(path);
            }
            return RunOutcome::Infrastructure {
                stage: RunStage::Running,
                reason: format!("cannot spawn {spawn_label:?}: {error}"),
            };
        }
    };

    let remaining_readers = Arc::new(AtomicUsize::new(0));
    let on_output = Arc::new(on_output);
    let stdout_thread = child.take_stdout().map(|pipe| {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_pipe_reader(
            pipe,
            RunOutputStream::Stdout,
            Arc::clone(&on_output),
            Arc::clone(&remaining_readers),
            redactor.clone(),
        )
    });
    let stderr_thread = child.take_stderr().map(|pipe| {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_pipe_reader(
            pipe,
            RunOutputStream::Stderr,
            Arc::clone(&on_output),
            Arc::clone(&remaining_readers),
            redactor,
        )
    });

    // The subprocess budget starts after spawn and pipe setup.
    let budget = RunBudget::start(budget.clock, budget.limit);
    if let (Some((service, handle)), Some(addresses)) = (service, host_addresses) {
        service.publish_ready(handle, budget.clock, addresses);
    }
    let mut readiness = container_ports
        .filter(|_| container.is_some())
        .map(super::service::ContainerReadiness::new);
    let poll = if service.is_some() {
        Duration::from_millis(100)
    } else {
        POLL_INTERVAL
    };
    let mut outcome = loop {
        if cancelled.load(Ordering::SeqCst) {
            break end_run(container, &mut child, RunOutcome::Cancelled);
        }
        if budget.remaining().is_zero() {
            break end_run(container, &mut child, RunOutcome::BudgetExpired);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some((file, path)) = status_channel.as_mut() {
                    break interpret_container_exit(
                        file,
                        path,
                        status,
                        if container.is_some_and(|spec| spec.host_env.transient_units) {
                            ContainerLauncher::TransientSystemdUnit
                        } else {
                            ContainerLauncher::DirectPodman
                        },
                    );
                }
                if let Some(code) = status.code() {
                    break RunOutcome::Exited { code };
                }
                if let Some(signal) = status.signal() {
                    break RunOutcome::Signalled { signal };
                }
                break RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!("process ended with unknown status {status}"),
                };
            }
            Ok(None) => {
                if let (Some(probe), Some(spec), Some((service, handle))) =
                    (&mut readiness, container, service)
                {
                    match probe.addresses(spec) {
                        Ok(Some(addresses)) => {
                            service.publish_ready(handle, budget.clock, addresses);
                            readiness = None;
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            break end_run(
                                container,
                                &mut child,
                                RunOutcome::Infrastructure {
                                    stage: RunStage::Running,
                                    reason,
                                },
                            )
                        }
                    }
                }
                budget.clock.wait_for_run(RunWait::Child, poll);
            }
            Err(error) => {
                break end_run(
                    container,
                    &mut child,
                    RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: format!("cannot wait on child process: {error}"),
                    },
                );
            }
        }
    };

    // Wait for stdout/stderr readers to reach EOF while continuing to enforce
    // budget and cancellation. A background descendant in the process group
    // that inherited stdout/stderr keeps the pipes open until it exits or the
    // group is killed.
    if service.is_some()
        && container.is_none()
        && matches!(
            outcome,
            RunOutcome::Exited { .. } | RunOutcome::Signalled { .. }
        )
    {
        // A service ends when its leader exits, even if a descendant still has
        // the pipes open. Drain output after terminating that process group.
        child.terminate_group(TERM_GRACE);
    }
    if matches!(
        outcome,
        RunOutcome::Exited { .. } | RunOutcome::Signalled { .. }
    ) {
        while remaining_readers.load(Ordering::SeqCst) > 0 {
            if cancelled.load(Ordering::SeqCst) {
                outcome = end_run(container, &mut child, RunOutcome::Cancelled);
                break;
            }
            if budget.remaining().is_zero() {
                outcome = end_run(container, &mut child, RunOutcome::BudgetExpired);
                break;
            }
            budget.clock.wait_for_run(RunWait::Output, POLL_INTERVAL);
        }
    }

    // Ensure no silent straggler in the process group outlives the run.
    child.kill_group();

    // Wait briefly for the reader threads to observe EOF after SIGKILL.
    let join_deadline = Instant::now() + POST_KILL_JOIN_GRACE;
    while remaining_readers.load(Ordering::SeqCst) > 0 && Instant::now() < join_deadline {
        thread::sleep(POLL_INTERVAL);
    }
    if remaining_readers.load(Ordering::SeqCst) == 0 {
        if let Some(handle) = stdout_thread {
            let _ = handle.join();
        }
        if let Some(handle) = stderr_thread {
            let _ = handle.join();
        }
    }
    if let Some((_, path)) = &status_channel {
        let _ = fs::remove_file(path);
    }
    outcome
}

fn spawn_pipe_reader<R, F>(
    mut pipe: R,
    stream: RunOutputStream,
    on_output: Arc<F>,
    remaining: Arc<AtomicUsize>,
    redactor: Option<SecretRedactor>,
) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    thread::spawn(move || {
        let mut buf = [0_u8; OUTPUT_CHUNK_BYTES];
        let mut scrubber = redactor.map(|r| r.stream());
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = match scrubber.as_mut() {
                        Some(scrubber) => scrubber.push(&buf[..n]),
                        None => buf[..n].to_vec(),
                    };
                    if !chunk.is_empty() {
                        on_output(stream, chunk);
                    }
                }
            }
        }
        if let Some(scrubber) = scrubber {
            let tail = scrubber.finish();
            if !tail.is_empty() {
                on_output(stream, tail);
            }
        }
        remaining.fetch_sub(1, Ordering::SeqCst);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use barge::testing::TempDir;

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
        assert!(!env.contains_key("CARGO_NET_GIT_FETCH_WITH_CLI"));
        assert!(!env.contains_key("GIT_CONFIG_KEY_1"));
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

    #[test]
    fn generic_podman_mounts_operator_tools_and_fails_if_one_disappears() {
        use barge::FakeOs;
        use barge::{Barge, VolumeRegistration};
        let temp = TempDir::new("barged-generic-mounts").unwrap();
        let volume = temp.child("volume");
        let build = temp.child("build");
        let checkout = build.join("checkout");
        let read_only = temp.child("tools-ro");
        let writable = temp.child("tools-rw");
        for path in [&volume, &checkout, &read_only, &writable] {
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
            barge_machine::RunMount {
                path: read_only.clone(),
                writable: false,
            },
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
        assert!(args.contains(&OsString::from(format!(
            "{}:{}:ro",
            read_only.display(),
            read_only.display()
        ))));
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
        fs::write(&cargo_config, "[net]\nretry = 2\n").expect("write cargo config.toml");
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
        assert!(
            volumes.contains(&format!("{}:{}", cargo_bin.display(), cargo_bin.display()).as_str())
        );
        assert!(volumes.contains(
            &format!("{}:{}", cargo_registry.display(), cargo_registry.display()).as_str()
        ));
        assert!(
            volumes.contains(&format!("{}:{}", cargo_git.display(), cargo_git.display()).as_str())
        );
        assert!(volumes
            .contains(&format!("{}:{}", cargo_config.display(), cargo_config.display()).as_str()));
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
        assert!(volumes
            .contains(&format!("{}:{}", rustup_home.display(), rustup_home.display()).as_str()));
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
        let helper = temp.child("exec-helper");
        fs::write(&helper, STATIC_EXEC_HELPER).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let output = Command::new(helper)
            .arg(EXEC_WAIT_SUBCOMMAND)
            .arg(&status)
            .args(["--read-env", "--", "/bin/sh", "-c",
                r#"if IFS= read -r unused; then exit 20; fi; printf '%s/%s' "$PAYLOAD" "$IMAGE_VAR""#])
            .env("PAYLOAD", "image default")
            .env("IMAGE_VAR", "kept")
            .stdin(stage_helper_env(&values).unwrap())
            .output()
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
        let helper = temp.child("exec-helper");
        fs::write(&helper, STATIC_EXEC_HELPER).expect("write static helper");
        let mut perms = fs::metadata(&helper).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&helper, perms).expect("chmod 755");

        let status_path = temp.child("status");
        let trap_out = temp.child("sigterm-seen");
        let mut child = Command::new(&helper)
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
            .stderr(Stdio::null())
            .spawn()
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
        let out_143 = Command::new(&helper)
            .args([
                EXEC_WAIT_SUBCOMMAND,
                status_143.to_str().expect("utf8 status"),
                "--",
                "/bin/sh",
                "-c",
                "exit 143",
            ])
            .status()
            .expect("run exit 143");
        assert_eq!(out_143.code(), Some(143));
        assert_eq!(fs::read_to_string(&status_143).unwrap().trim(), "exit 143");

        let status_sig = temp.child("status-sig");
        let out_sig = Command::new(&helper)
            .args([
                EXEC_WAIT_SUBCOMMAND,
                status_sig.to_str().expect("utf8 status"),
                "--",
                "/bin/sh",
                "-c",
                "kill -TERM $$",
            ])
            .status()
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
        let race_status = race_cmd.status().expect("run startup-race helper");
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
        let helper = temp.child("exec-helper");
        fs::write(&helper, STATIC_EXEC_HELPER).expect("write static helper");
        let mut perms = fs::metadata(&helper).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&helper, perms).expect("chmod 755");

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

        let mut get_ok = Command::new(&helper)
            .args([
                GIT_CREDENTIAL_SUBCOMMAND,
                sock_path.to_str().expect("utf8 sock"),
                "get",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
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

        let mut get_denied = Command::new(&helper)
            .args([
                GIT_CREDENTIAL_SUBCOMMAND,
                sock_path.to_str().expect("utf8 sock"),
                "get",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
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

        let store_status = Command::new(&helper)
            .args([
                GIT_CREDENTIAL_SUBCOMMAND,
                sock_path.to_str().expect("utf8 sock"),
                "store",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .status()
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
}
