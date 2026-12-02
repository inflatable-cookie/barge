//! Process-group command execution, strict environment construction,
//! budgeted toolchain verification, budget enforcement and cancellation.
//!
//! Tom's limits (docs/knowledge/machines.md):
//! - Command is argv only, with no shell.
//! - Environment is the explicit allowlist from the request plus `HOME`,
//!   `PATH` (with `~/.cargo/bin`) and `USER`, and executor-managed build-area
//!   paths (`CARGO_TARGET_DIR`, `TMPDIR`, `TMP`, `TEMP`) that the allowlist
//!   cannot override. Nothing else is inherited.
//! - Runs as `barged`'s own unprivileged user in its own process group.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{RunOutcome, RunStage};
use barge_machine::RunOutputStream;

use crate::{Error, Result};

/// Environment variables owned by the executor; callers cannot override them.
pub(crate) const RESERVED_ENV_VARS: &[&str] = &[
    "CARGO_TARGET_DIR",
    "TMPDIR",
    "TMP",
    "TEMP",
    "HOME",
    "PATH",
    "USER",
];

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
}

impl HostEnv {
    /// Capture `HOME`, `PATH` and `USER` from the current unprivileged user.
    pub fn from_process() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
        let user = std::env::var("USER").unwrap_or_default();
        Self { home, path, user }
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
pub(crate) fn validate_caller_env(env: &BTreeMap<String, String>) -> Result<()> {
    for (key, value) in env {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(Error::new(format!("invalid environment key {key:?}")));
        }
        if value.contains('\0') {
            return Err(Error::new(format!(
                "environment variable {key:?} contains a NUL byte"
            )));
        }
        if RESERVED_ENV_VARS.contains(&key.as_str()) {
            return Err(Error::new(format!(
                "environment variable {key:?} is managed by barged and cannot be overridden"
            )));
        }
    }
    Ok(())
}

/// Build the sanitized environment map for a run inside `build_root`.
pub(crate) fn build_run_env(
    host: &HostEnv,
    caller_env: &BTreeMap<String, String>,
    build_root: &Path,
    git_https_rewrite: bool,
    git_https_rewrite_hosts: &[String],
) -> Result<BTreeMap<String, String>> {
    validate_caller_env(caller_env)?;
    let target_dir = build_root.join("target");
    let tmp_dir = build_root.join("tmp");
    fs::create_dir_all(&target_dir).map_err(|error| {
        Error::new(format!(
            "cannot create target directory {}: {error}",
            target_dir.display()
        ))
    })?;
    fs::create_dir_all(&tmp_dir).map_err(|error| {
        Error::new(format!(
            "cannot create tmp directory {}: {error}",
            tmp_dir.display()
        ))
    })?;

    let mut env = caller_env.clone();
    env.insert("HOME".to_string(), host.home.to_string_lossy().into_owned());
    env.insert("PATH".to_string(), host.path_with_cargo_bin());
    env.insert("USER".to_string(), host.user.clone());
    env.insert(
        "CARGO_TARGET_DIR".to_string(),
        target_dir.to_string_lossy().into_owned(),
    );
    let tmp_str = tmp_dir.to_string_lossy().into_owned();
    env.insert("TMPDIR".to_string(), tmp_str.clone());
    env.insert("TMP".to_string(), tmp_str.clone());
    env.insert("TEMP".to_string(), tmp_str);

    if git_https_rewrite {
        env.insert(
            "CARGO_NET_GIT_FETCH_WITH_CLI".to_string(),
            "true".to_string(),
        );
        let entries = git_https_rewrite_hosts
            .iter()
            .flat_map(|host| {
                let key = format!("url.https://{host}/.insteadOf");
                [
                    (key.clone(), format!("ssh://git@{host}/")),
                    (key, format!("git@{host}:")),
                ]
            })
            .collect::<Vec<_>>();
        append_git_config(&mut env, &entries)?;
    }

    Ok(env)
}

/// Append Barge's Git config entries after any entries supplied by the caller.
fn append_git_config(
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
pub(crate) fn check_toolchain(
    checkout_dir: &Path,
    command: &[String],
    env: &BTreeMap<String, String>,
    budget: Duration,
    cancelled: &Arc<AtomicBool>,
) -> std::result::Result<Option<String>, ToolchainFailure> {
    let has_toolchain_file = checkout_dir.join("rust-toolchain.toml").exists()
        || checkout_dir.join("rust-toolchain").exists();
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

    let outcome = run_command(
        checkout_dir,
        &probe_argv,
        env,
        budget,
        cancelled,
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
    }
}

/// Spawn `argv` (no shell) in its own process group, stream stdout/stderr via
/// `on_output`, and enforce `budget` and `cancelled` both while the leader is
/// running and while any descendant in the process group holds stdout/stderr
/// open.
pub(crate) fn run_command<F>(
    checkout_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: Duration,
    cancelled: &Arc<AtomicBool>,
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

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(checkout_dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and places
    // the child in a new process group whose pgid equals its pid so budget
    // expiry or cancellation signals the whole tree without process scanning.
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
            return RunOutcome::Infrastructure {
                stage: RunStage::Running,
                reason: format!("cannot spawn {program:?}: {error}"),
            };
        }
    };

    let pgid = child.id();
    let remaining_readers = Arc::new(AtomicUsize::new(0));
    let on_output = Arc::new(on_output);
    let stdout_thread = child.stdout.take().map(|pipe| {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_pipe_reader(
            pipe,
            RunOutputStream::Stdout,
            Arc::clone(&on_output),
            Arc::clone(&remaining_readers),
        )
    });
    let stderr_thread = child.stderr.take().map(|pipe| {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_pipe_reader(
            pipe,
            RunOutputStream::Stderr,
            Arc::clone(&on_output),
            Arc::clone(&remaining_readers),
        )
    });

    let started = Instant::now();
    let mut outcome = loop {
        if cancelled.load(Ordering::SeqCst) {
            kill_process_group(pgid, &mut child);
            break RunOutcome::Cancelled;
        }
        if started.elapsed() >= budget {
            kill_process_group(pgid, &mut child);
            break RunOutcome::BudgetExpired;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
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
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(error) => {
                kill_process_group(pgid, &mut child);
                break RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!("cannot wait on child process: {error}"),
                };
            }
        }
    };

    // Wait for stdout/stderr readers to reach EOF while continuing to enforce
    // budget and cancellation. A background descendant in the process group
    // that inherited stdout/stderr keeps the pipes open until it exits or the
    // group is killed.
    if matches!(
        outcome,
        RunOutcome::Exited { .. } | RunOutcome::Signalled { .. }
    ) {
        while remaining_readers.load(Ordering::SeqCst) > 0 {
            if cancelled.load(Ordering::SeqCst) {
                sigkill_process_group(pgid);
                outcome = RunOutcome::Cancelled;
                break;
            }
            if started.elapsed() >= budget {
                sigkill_process_group(pgid);
                outcome = RunOutcome::BudgetExpired;
                break;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    // Ensure no silent straggler in the process group outlives the run.
    sigkill_process_group(pgid);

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
    outcome
}

fn spawn_pipe_reader<R, F>(
    mut pipe: R,
    stream: RunOutputStream,
    on_output: Arc<F>,
    remaining: Arc<AtomicUsize>,
) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    thread::spawn(move || {
        let mut buf = [0_u8; OUTPUT_CHUNK_BYTES];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => on_output(stream, buf[..n].to_vec()),
            }
        }
        remaining.fetch_sub(1, Ordering::SeqCst);
    })
}

fn sigkill_process_group(pgid: u32) {
    if let Ok(pgid_i32) = i32::try_from(pgid) {
        // SAFETY: `pgid_i32` is the child's own process group created by
        // `setpgid(0, 0)`. Signalling `-pgid_i32` targets only that group.
        unsafe {
            libc::kill(-pgid_i32, libc::SIGKILL);
        }
    }
}

fn kill_process_group(pgid: u32, child: &mut Child) {
    let Ok(pgid_i32) = i32::try_from(pgid) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    // SAFETY: `pgid_i32` is the child's own process group created by `setpgid(0, 0)`.
    // Sending a signal to `-pgid_i32` targets only that process group.
    unsafe {
        libc::kill(-pgid_i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            // Also clear any descendants that ignored SIGTERM.
            sigkill_process_group(pgid);
            return;
        }
        thread::sleep(POLL_INTERVAL);
    }
    sigkill_process_group(pgid);
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use barge::testing::TempDir;

    use super::{build_run_env, HostEnv};

    fn host_env(temp: &TempDir) -> HostEnv {
        HostEnv {
            home: temp.child("home"),
            path: "/usr/bin:/bin".to_string(),
            user: "barged-test".to_string(),
        }
    }

    #[test]
    fn builds_github_https_rewrite_environment_by_default() {
        let temp = TempDir::new("barged-run-env-defaults").unwrap();
        let hosts = vec!["github.com".to_string()];
        let env = build_run_env(
            &host_env(&temp),
            &BTreeMap::new(),
            &temp.child("build"),
            true,
            &hosts,
        )
        .unwrap();

        assert_eq!(env.get("CARGO_NET_GIT_FETCH_WITH_CLI").unwrap(), "true");
        assert_eq!(env.get("GIT_CONFIG_COUNT").unwrap(), "2");
        assert_eq!(
            env.get("GIT_CONFIG_KEY_0").unwrap(),
            "url.https://github.com/.insteadOf"
        );
        assert_eq!(
            env.get("GIT_CONFIG_VALUE_0").unwrap(),
            "ssh://git@github.com/"
        );
        assert_eq!(
            env.get("GIT_CONFIG_KEY_1").unwrap(),
            "url.https://github.com/.insteadOf"
        );
        assert_eq!(env.get("GIT_CONFIG_VALUE_1").unwrap(), "git@github.com:");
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
        let env = build_run_env(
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
        let env = build_run_env(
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
        let error = build_run_env(
            &host_env(&temp),
            &caller_env,
            &temp.child("build"),
            true,
            &["github.com".to_string()],
        )
        .unwrap_err();

        assert!(error.to_string().contains("GIT_CONFIG_COUNT"));
    }
}
