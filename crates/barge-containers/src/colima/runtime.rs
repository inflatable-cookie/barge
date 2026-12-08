//! Colima profile runtime lifecycle: listing, liveness, ensure-running,
//! idle `mountInotify` migration, containerd/BuildKit readiness, unit start,
//! and in-place degraded SSH-agent recovery.

use std::ffi::OsString;
use std::fmt;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use super::command::{
    colima_status_command, colima_stop_command, configure_colima_start_with_home,
};
use super::lock::{ColimaProfileBringupGuard, ProfileLock};
use super::ssh_agent::SshAgentSymlinkRepair;
use super::state::{
    classify_colima_observation, parse_colima_running, ColimaObservation, ColimaObservationDetail,
    ManagedColimaProfileDrift,
};
use super::{validate_profile_name, Colima};
use crate::{Error, Invocation};

/// Timeout for starting an existing stopped Colima profile, including host load.
pub const COLIMA_START_TIMEOUT: Duration = Duration::from_secs(180);

/// A profile that does not exist yet pays for the VM image, its boot and the
/// boot provisioning, so creating it is bounded further out than starting a
/// stopped one. Without this a deleted profile could never finish its first
/// boot inside the start bound.
pub const COLIMA_CREATE_TIMEOUT: Duration = Duration::from_secs(300);

/// Timeout for containerd and BuildKit to become ready after a VM start.
pub const COLIMA_RUNTIME_READY_TIMEOUT: Duration = Duration::from_secs(90);

/// Grace period for an already-running profile's runtime probes before trying
/// a bounded unit start.
pub const COLIMA_RUNNING_PROFILE_GRACE: Duration = Duration::from_secs(30);

/// Upper bound on one containerd or BuildKit readiness probe.
pub const COLIMA_RUNTIME_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Polling interval between readiness probe attempts.
pub const COLIMA_RUNTIME_PROBE_INTERVAL: Duration = Duration::from_millis(500);

/// Default timeout for a `colima status` or `colima list` probe.
pub const COLIMA_STATUS_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for stopping a Colima profile cleanly.
pub const COLIMA_STOP_TIMEOUT: Duration = Duration::from_secs(45);

/// Bound for starting stopped runtime units inside a running VM, and for the
/// readiness re-check that follows, before refusing without restarting the VM.
pub const COLIMA_UNIT_START_TIMEOUT: Duration = Duration::from_secs(30);

const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

/// A Colima lifecycle operation failed or refused. Diagnostics never include
/// subprocess arguments or environment values. Control-command output is bounded.
#[derive(Debug)]
#[non_exhaustive]
pub enum ColimaError {
    /// A lower-level specification, I/O, or subprocess error.
    Engine(Error),
    /// A Colima control command exited unsuccessfully.
    CommandFailed {
        /// Static operation label.
        operation: &'static str,
        /// Exit code, if the process exited normally.
        code: Option<i32>,
        /// Bounded, sanitized standard output.
        stdout: String,
        /// Bounded, sanitized standard error.
        stderr: String,
    },
    /// A Colima control command exceeded its deadline.
    Timeout {
        /// Static operation label.
        operation: &'static str,
        /// Configured timeout duration.
        timeout: Duration,
    },
    /// Lifecycle policy refused to proceed (for example under-floor RAM,
    /// unknown status, unmanaged creation, no-change mode, degraded start
    /// without a live agent, or unready units).
    Refused {
        /// Static operation label.
        operation: &'static str,
        /// Operator-facing explanation and next step.
        message: String,
    },
    /// An explicit lifecycle operation could not take the exclusive lock.
    Busy {
        /// Static operation label.
        operation: &'static str,
        /// Name of the locked profile.
        profile: String,
    },
    /// A Colima command produced output that could not be parsed.
    Parse {
        /// Static operation label.
        operation: &'static str,
        /// Parse error detail (never raw output lines).
        detail: &'static str,
    },
    /// Host Colima execution was attempted on a platform other than macOS.
    UnsupportedPlatform {
        /// Static operation label.
        operation: &'static str,
    },
}

impl From<Error> for ColimaError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

impl fmt::Display for ColimaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => write!(f, "{error}"),
            Self::CommandFailed {
                operation, code, ..
            } => match code {
                Some(code) => write!(f, "{operation} failed (exit code {code})"),
                None => write!(
                    f,
                    "{operation} failed (no exit code: the command ended on a signal)"
                ),
            },
            Self::Timeout { operation, timeout } => write!(
                f,
                "{operation} timed out after {}: owned capture child terminated and reaped",
                format_timeout_duration(*timeout)
            ),
            Self::Refused { operation, message } => write!(f, "{operation}: {message}"),
            Self::Busy { operation, profile } => {
                write!(
                    f,
                    "{operation}: Colima profile `{profile}` has an active lifecycle lock"
                )
            }
            Self::Parse { operation, detail } => write!(f, "{operation}: {detail}"),
            Self::UnsupportedPlatform { operation } => {
                write!(f, "{operation} is only supported on macOS")
            }
        }
    }
}

impl std::error::Error for ColimaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Engine(error) => Some(error),
            _ => None,
        }
    }
}

/// Internal capture of a failed control command, used only for bounded
/// classification (such as degraded-start detection) before being converted to
/// the bounded public [`ColimaError::CommandFailed`].
pub(super) struct CapturedCommandFailure {
    pub(super) operation: &'static str,
    pub(super) code: Option<i32>,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl CapturedCommandFailure {
    fn into_public_error(self) -> ColimaError {
        ColimaError::CommandFailed {
            operation: self.operation,
            code: self.code,
            stdout: sanitize_output(&self.stdout),
            stderr: sanitize_output(&self.stderr),
        }
    }
}

/// Gate host Colima execution to macOS while keeping pure parsing and planning
/// portable across platforms.
pub(super) fn require_macos_host(
    host_os: &str,
    operation: &'static str,
) -> Result<(), ColimaError> {
    if host_os == "macos" {
        Ok(())
    } else {
        Err(ColimaError::UnsupportedPlatform { operation })
    }
}

/// Strip control characters and limit each diagnostic stream to 16 KiB.
pub(super) fn sanitize_output(input: &str) -> String {
    const LIMIT: usize = 16 * 1024;
    let mut out = String::new();
    for ch in input.trim().chars() {
        let ch = if ch.is_control() && !matches!(ch, '\n' | '\t') {
            ' '
        } else {
            ch
        };
        if out.len() + ch.len_utf8() > LIMIT {
            break;
        }
        out.push(ch);
    }
    out
}

/// Format a timeout budget without truncating positive sub-second values to `0s`.
pub fn format_timeout_duration(duration: Duration) -> String {
    if duration.is_zero() {
        return "0s".to_owned();
    }
    if duration < Duration::from_secs(1) {
        let millis = duration.as_millis();
        return if millis == 0 {
            "<1ms".to_owned()
        } else {
            format!("{millis}ms")
        };
    }
    format!("{}s", duration.as_secs())
}

/// Whether Colima recovery guidance targets a person at a terminal or an
/// automated caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColimaAdviceMode {
    /// A person at an interactive terminal who can act on profile-wide commands.
    Interactive,
    /// Automation, CI, JSON output, or a non-interactive caller that must not
    /// stop or restart a shared profile.
    Automated,
}

/// Caller environment signals used to choose [`ColimaAdviceMode`].
///
/// Start with [`Self::default`] and set the signals available to the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallerContext {
    /// Whether standard input is a terminal.
    pub stdin_is_terminal: bool,
    /// Whether standard output is a terminal.
    pub stdout_is_terminal: bool,
    /// Whether structured JSON output was requested.
    pub json_output: bool,
    /// Whether the process runs under CI.
    pub in_ci: bool,
    /// Whether the process runs inside a managed non-interactive pane.
    pub in_managed_pane: bool,
    /// Whether interactive prompts or actions are allowed.
    pub prompt_allowed: bool,
}

impl ColimaAdviceMode {
    /// Classify a caller from its terminal, CI, output and prompt signals.
    pub fn for_caller(context: CallerContext) -> Self {
        if context.stdin_is_terminal
            && context.stdout_is_terminal
            && !context.json_output
            && !context.in_ci
            && !context.in_managed_pane
            && context.prompt_allowed
        {
            Self::Interactive
        } else {
            Self::Automated
        }
    }
}

/// Render a guarded force-stop hint for refusals that require manual cleanup.
pub fn colima_profile_force_stop_advice(profile: &str, mode: ColimaAdviceMode) -> String {
    colima_profile_force_stop_advice_for("Barge", profile, mode)
}

/// Render force-stop advice naming the calling tool.
pub fn colima_profile_force_stop_advice_for(
    caller: &str,
    profile: &str,
    mode: ColimaAdviceMode,
) -> String {
    let caller = if caller.trim().is_empty() {
        "Barge"
    } else {
        caller.trim()
    };
    match mode {
        ColimaAdviceMode::Interactive => format!(
            "Verify profile pidfile ownership before manually running `colima stop -p {profile} --force`; this stops every container on the shared profile. {caller} did not run it."
        ),
        ColimaAdviceMode::Automated => format!(
            "Colima profile `{profile}` is shared across checkouts. Automated runs must not stop or restart it; report the degraded profile to the host operator. {caller} did not run it."
        ),
    }
}

/// Render recovery guidance without suggesting profile-wide actions to
/// automation.
pub fn colima_profile_recovery_advice(profile: &str, mode: ColimaAdviceMode) -> String {
    match mode {
        ColimaAdviceMode::Interactive => format!(
            "Fix: `colima stop --profile {profile} && colima start --profile {profile}`. This stops every container on that profile."
        ),
        ColimaAdviceMode::Automated => format!(
            "report the degraded profile to the host operator; Colima profile `{profile}` is shared across checkouts and automated runs must not stop or restart it."
        ),
    }
}

/// One row from `colima list --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColimaProfileEntry {
    /// Profile name.
    pub name: String,
    /// Colima's reported status (e.g. `Running`, `Stopped`).
    pub status: String,
    /// Explicit Colima runtime, or empty for older/mocked output.
    pub runtime: String,
    /// Allocated vCPUs.
    pub cpus: u64,
    /// Allocated memory in bytes.
    pub memory: u64,
    /// Allocated disk in bytes.
    pub disk: u64,
}

/// Runtime and VM state for a named Colima profile.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColimaProfileInfo {
    /// Colima's profile status, compared case-insensitively with `running`.
    pub status: String,
    /// Explicit Colima runtime, or `None` for older/mocked output.
    pub runtime: Option<String>,
}

impl ColimaProfileInfo {
    /// Whether this profile can be used through Colima's nerdctl interface.
    pub fn supports_nerdctl(&self) -> bool {
        self.runtime.as_deref().is_none_or(runtime_supports_nerdctl)
    }

    /// Whether Colima reports the profile's VM as running.
    pub fn is_running(&self) -> bool {
        self.status.eq_ignore_ascii_case("running")
    }
}

/// What one managed-profile ensure did, including any actionable warnings
/// observed while reusing a running profile (managed drift, config-write
/// failures, or deferred `mountInotify` migration).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColimaEnsureReport {
    /// The profile was not running (or was migrated), so this call started it.
    pub started: bool,
    /// The profile was created by this call. Every owned container admitted
    /// against the previous profile is gone or stale, so a retained container
    /// admission recorded earlier is void.
    pub profile_created_or_restarted: bool,
    /// Actionable warnings for the caller (for example managed drift on a
    /// running profile, failed config writes, or deferred `mountInotify`
    /// migration).
    pub warnings: Vec<String>,
}

/// What the one managed-profile entry point did to reach a running profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ColimaProfileAction {
    /// The profile was already running with managed settings.
    Reused,
    /// The profile did not exist: first use, or the user deleted it.
    Created,
    /// The profile existed but its VM was stopped (or migrated).
    Started,
}

impl ColimaProfileAction {
    /// Whether this call replaced the profile the previous generation ran on.
    fn recreates_profile(self) -> bool {
        matches!(self, Self::Created)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MountInotifyMigration {
    /// `mountInotify` is already false/missing or the profile is unmanaged.
    NotNeeded,
    /// Profile was cleanly stopped and restarted with `mountInotify: false`.
    Migrated,
    /// `mountInotify: true` is live, and migration was deferred (automated mode,
    /// running containers, failed `ps -q`, or concurrent bring-up lock).
    Deferred(&'static str),
}

impl MountInotifyMigration {
    fn is_deferred(self) -> bool {
        matches!(self, Self::Deferred(_))
    }
}

enum EnsureProfileLock {
    Exclusive(ProfileLock),
    Shared(Option<ProfileLock>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartTimeoutProfileStatus {
    Running,
    Stopped,
    Broken,
    Unknown,
}

/// Whether `colima status` or runtime output indicates Colima lost its runtime
/// record (`error retrieving current runtime: empty value`).
pub fn colima_output_looks_like_runtime_state_loss(stdout: &str, stderr: &str) -> bool {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    combined.contains("error retrieving current runtime: empty value")
        || (combined.contains("current runtime") && combined.contains("empty value"))
}

/// Parse newline-delimited JSON rows produced by `colima list --json`.
pub fn parse_colima_profiles(stdout: &str) -> Result<Vec<ColimaProfileEntry>, ColimaError> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: JsonValue = serde_json::from_str(line).map_err(|_| ColimaError::Parse {
                operation: "colima list",
                detail: "failed to parse `colima list --json` row",
            })?;
            Ok(ColimaProfileEntry {
                name: required_str(&value, "name", "missing `name` in `colima list --json` row")?,
                runtime: value
                    .get("runtime")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                status: required_str(
                    &value,
                    "status",
                    "missing `status` in `colima list --json` row",
                )?,
                cpus: required_u64(&value, "cpus", "missing `cpus` in `colima list --json` row")?,
                memory: required_u64(
                    &value,
                    "memory",
                    "missing `memory` in `colima list --json` row",
                )?,
                disk: required_u64(&value, "disk", "missing `disk` in `colima list --json` row")?,
            })
        })
        .collect()
}

fn required_str(
    value: &JsonValue,
    field: &'static str,
    detail: &'static str,
) -> Result<String, ColimaError> {
    value
        .get(field)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .ok_or(ColimaError::Parse {
            operation: "colima list",
            detail,
        })
}

fn required_u64(
    value: &JsonValue,
    field: &'static str,
    detail: &'static str,
) -> Result<u64, ColimaError> {
    value
        .get(field)
        .and_then(JsonValue::as_u64)
        .ok_or(ColimaError::Parse {
            operation: "colima list",
            detail,
        })
}

fn runtime_supports_nerdctl(runtime: &str) -> bool {
    runtime.is_empty() || runtime.eq_ignore_ascii_case("containerd")
}

/// Filter `profiles` to running profiles compatible with `nerdctl`.
pub fn running_nerdctl_profile_names(profiles: &[ColimaProfileEntry]) -> Vec<String> {
    profiles
        .iter()
        .filter(|entry| {
            runtime_supports_nerdctl(&entry.runtime) && entry.status.eq_ignore_ascii_case("running")
        })
        .map(|entry| entry.name.clone())
        .collect()
}

/// Partition `nerdctl`-compatible profiles into `(running, stopped)`.
pub fn nerdctl_profile_names_for_all_states(
    entries: &[ColimaProfileEntry],
) -> (Vec<String>, Vec<String>) {
    let mut running = Vec::new();
    let mut stopped = Vec::new();
    for entry in entries {
        if !runtime_supports_nerdctl(&entry.runtime) {
            continue;
        }
        if entry.status.eq_ignore_ascii_case("running") {
            running.push(entry.name.clone());
        } else {
            stopped.push(entry.name.clone());
        }
    }
    (running, stopped)
}

/// Arguments for probing containerd readiness on `profile`.
pub fn colima_runtime_probe_args(profile: &str) -> Vec<OsString> {
    colima_nerdctl_args(profile, &["info"])
}

/// Arguments for probing BuildKit readiness on `profile`.
pub fn colima_buildkit_probe_args(profile: &str) -> Vec<OsString> {
    vec![
        OsString::from("ssh"),
        OsString::from("--profile"),
        OsString::from(profile),
        OsString::from("--"),
        OsString::from("sudo"),
        OsString::from("-n"),
        OsString::from("buildctl"),
        OsString::from("debug"),
        OsString::from("workers"),
    ]
}

fn colima_nerdctl_args(profile: &str, docker_args: &[&str]) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("nerdctl"),
        OsString::from("--profile"),
        OsString::from(profile),
        OsString::from("--"),
    ];
    args.extend(docker_args.iter().map(OsString::from));
    args
}

impl Colima {
    fn start_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(timeout) = self.start_timeout_override {
            return timeout;
        }
        COLIMA_START_TIMEOUT
    }

    /// Render force-stop advice using this handle's caller name.
    pub fn profile_force_stop_advice(&self, profile: &str, mode: ColimaAdviceMode) -> String {
        colima_profile_force_stop_advice_for(self.caller_name(), profile, mode)
    }

    /// List all Colima profiles from `colima list --json`. macOS only.
    pub fn list_profiles(&self) -> Result<Vec<ColimaProfileEntry>, ColimaError> {
        require_macos_host(self.host_os(), "colima list")?;
        let mut command = self.colima_command();
        command.args(["list", "--json"]);
        let output = run_capture(command, "colima list", COLIMA_STATUS_TIMEOUT)?;
        parse_colima_profiles(&String::from_utf8_lossy(&output.stdout))
    }

    /// Read the runtime and state for a named Colima profile, including
    /// profiles that cannot be used with `nerdctl`. macOS only.
    pub fn profile_info(&self, profile: &str) -> Result<Option<ColimaProfileInfo>, ColimaError> {
        require_macos_host(self.host_os(), "colima profile info")?;
        validate_profile_name(profile)?;
        Ok(self
            .list_profiles()?
            .into_iter()
            .find(|entry| entry.name == profile)
            .map(|entry| ColimaProfileInfo {
                status: entry.status,
                runtime: (!entry.runtime.is_empty()).then_some(entry.runtime),
            }))
    }

    /// Names of currently running Colima profiles compatible with `nerdctl`.
    /// macOS only.
    pub fn running_nerdctl_profiles(&self) -> Result<Vec<String>, ColimaError> {
        require_macos_host(self.host_os(), "colima list")?;
        let entries = self.list_profiles()?;
        Ok(running_nerdctl_profile_names(&entries))
    }

    /// Read-only liveness probe for `profile`. macOS only.
    pub fn is_running(&self, profile: &str) -> Result<bool, ColimaError> {
        self.is_running_with_deadline(profile, None)
    }

    /// Deadline-aware read-only liveness probe. An expired deadline never
    /// spawns a subprocess. macOS only.
    pub fn is_running_with_deadline(
        &self,
        profile: &str,
        deadline: Option<Instant>,
    ) -> Result<bool, ColimaError> {
        require_macos_host(self.host_os(), "colima status")?;
        validate_profile_name(profile)?;
        let output = self.colima_status_output(profile, deadline)?;
        if !output.status.success() {
            return Ok(false);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        Ok(parse_colima_running(&stdout, &stderr))
    }

    /// Observe whether `profile` is running, stopped, or unavailable without
    /// flattening unknown probe failures into stopped. macOS only.
    ///
    /// # Errors
    /// Returns an error for an invalid profile name, unsupported platform,
    /// subprocess launch failure, or expired deadline.
    pub fn observe(&self, profile: &str) -> Result<ColimaObservation, ColimaError> {
        require_macos_host(self.host_os(), "colima status")?;
        validate_profile_name(profile)?;
        let output = self.colima_status_output(profile, None)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        Ok(classify_colima_observation(
            output.status.success(),
            &stdout,
            &stderr,
        ))
    }

    /// Observe status and retain bounded diagnostic output for an unavailable probe.
    pub fn observe_detail(&self, profile: &str) -> Result<ColimaObservationDetail, ColimaError> {
        require_macos_host(self.host_os(), "colima status")?;
        validate_profile_name(profile)?;
        let output = self.colima_status_output(profile, None)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        Ok(
            match classify_colima_observation(output.status.success(), &stdout, &stderr) {
                ColimaObservation::Running => ColimaObservationDetail::Running,
                ColimaObservation::Stopped => ColimaObservationDetail::Stopped,
                ColimaObservation::Unavailable => {
                    let stderr = sanitize_output(&stderr);
                    let stdout = sanitize_output(&stdout);
                    let detail = match (stderr.is_empty(), stdout.is_empty()) {
                        (false, false) => format!("stderr: {stderr}\nstdout: {stdout}"),
                        (false, true) => stderr,
                        (true, false) => stdout,
                        (true, true) => format!("colima status: {}", output.status),
                    };
                    ColimaObservationDetail::Unavailable { detail }
                }
            },
        )
    }

    /// Gracefully stop a managed profile, including any workload still running on it.
    /// A configured lifecycle lock must be exclusively available. macOS only.
    ///
    /// # Errors
    /// Returns [`ColimaError::Busy`] when another caller holds the lock.
    /// Refuses an undeclared profile or missing Colima home and propagates
    /// stop failures and timeouts. Use [`Self::reset_profile`] for explicit
    /// hostagent cleanup and stopped-state verification.
    pub fn stop_profile(&self, profile: &str) -> Result<(), ColimaError> {
        let operation = "colima stop";
        require_macos_host(self.host_os(), operation)?;
        validate_profile_name(profile)?;
        self.require_managed(profile, operation)?;
        self.require_colima_home(operation)?;
        let _lock = self.exclusive_profile_lock(profile, operation)?;
        self.stop_profile_under_lock(profile)
    }

    pub(super) fn stop_profile_under_lock(&self, profile: &str) -> Result<(), ColimaError> {
        let stop = colima_stop_command(profile);
        let mut command = self.colima_command();
        command.args(&stop.args);
        run_capture(command, stop.label, COLIMA_STOP_TIMEOUT).map(|_| ())
    }

    /// Acquire a shared Colima profile lock across container bring-up so a
    /// concurrent interactive invocation cannot stop the VM between `ps -q`
    /// and `colima stop`. Returns an unlocked guard if no lock directory is
    /// configured. macOS only.
    pub fn acquire_bringup_guard(
        &self,
        profile: &str,
    ) -> Result<ColimaProfileBringupGuard, ColimaError> {
        require_macos_host(self.host_os(), "colima profile lock")?;
        validate_profile_name(profile)?;
        let Some(lock_dir) = self.lock_dir() else {
            return Ok(ColimaProfileBringupGuard::empty());
        };
        Ok(ProfileLock::acquire_shared(lock_dir, profile)?.into_guard())
    }

    /// Ensure `profile` is running and its containerd/BuildKit runtime is
    /// ready, returning the transition report (including actionable warnings)
    /// and a held shared bring-up guard. macOS only.
    ///
    /// A missing managed profile is created; a stopped managed profile is
    /// started with its managed settings; a stopped unmanaged profile is
    /// started with bare `colima start --profile <profile>` (no configuration
    /// overrides) while a missing unmanaged profile is refused. An already
    /// running profile is reused without stopping or restarting it unless
    /// interactive idle `mountInotify: true` migration applies to a managed
    /// profile. Config drift on a running profile is reported. A merge requires
    /// the exclusive lifecycle lock and a successful idle container check.
    /// Retain the guard until the workload is visible to Colima's container
    /// inventory. Acquiring the shared guard can wait behind an exclusive lock.
    ///
    /// # Errors
    /// Returns a typed error if status cannot be established, the profile
    /// cannot be started or made ready, or the platform is unsupported.
    pub fn ensure_profile_running(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        advice_mode: ColimaAdviceMode,
    ) -> Result<(ColimaEnsureReport, ColimaProfileBringupGuard), ColimaError> {
        require_macos_host(self.host_os(), "colima ensure")?;
        validate_profile_name(profile)?;
        let (action, warnings, guard) =
            self.ensure_colima_profile_running_inner(profile, explicit_disk_gib, advice_mode)?;
        let report = ColimaEnsureReport {
            started: action != ColimaProfileAction::Reused,
            profile_created_or_restarted: action.recreates_profile(),
            warnings,
        };
        Ok((report, guard))
    }

    /// The no-change form of [`Colima::ensure_profile_running`]: succeeds only
    /// when `profile` is already running, has no managed drift, and its
    /// containerd/BuildKit runtime is ready. Refuses before any start, create,
    /// restart, config rewrite, or unit start can run. macOS only.
    /// For workload activation after this check, hold a guard from
    /// [`Self::acquire_bringup_guard`] across both operations.
    pub fn verify_profile_no_change(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
    ) -> Result<ColimaEnsureReport, ColimaError> {
        require_macos_host(self.host_os(), "colima no-change check")?;
        validate_profile_name(profile)?;
        let refusal = |reason: &str, next: String| {
            ColimaError::Refused {
            operation: "Colima profile no-change check",
            message: format!(
                "Colima profile `{profile}` {reason}\nno-change mode refuses to start, create, restart, rewrite or unit-start the shared profile\nnext: {next}"
            ),
        }
        };
        if !self.is_running(profile)? {
            return Err(refusal(
                "is not running",
                format!(
                    "start it with `colima start --profile {profile}` or run without no-change mode"
                ),
            ));
        }
        match self.drift(profile) {
            Some(ManagedColimaProfileDrift::MountsUnreadable) => {
                return Err(refusal(
                    "has a mount configuration that needs review",
                    "check the mounts in colima.yaml against the declared list".to_owned(),
                ));
            }
            Some(_) => {
                return Err(refusal(
                    "has managed settings that differ from the declared plan",
                    format!("restart it deliberately with `colima restart {profile}` or run without no-change mode"),
                ));
            }
            None => {}
        }
        ensure_running_profile_runtime_ready(
            self.caller_name(),
            profile,
            COLIMA_RUNNING_PROFILE_GRACE,
            advice_mode,
            |timeout| self.wait_for_runtime_ready_detail(profile, timeout),
            || {
                Err(
                    "containerd/BuildKit units are not running and would need a unit start"
                        .to_owned(),
                )
            },
        )?;
        Ok(ColimaEnsureReport::default())
    }

    /// Wait until both containerd (`nerdctl info`) and BuildKit
    /// (`buildctl debug workers`) respond inside `profile`, bounded by
    /// `timeout`. macOS only.
    pub fn wait_for_runtime_ready(
        &self,
        profile: &str,
        timeout: Duration,
    ) -> Result<(), ColimaError> {
        require_macos_host(self.host_os(), "colima runtime readiness")?;
        validate_profile_name(profile)?;
        self.wait_for_runtime_ready_detail(profile, timeout)
            .map_err(|detail| ColimaError::Refused {
                operation: "Colima runtime readiness",
                message: detail,
            })
    }

    /// Start containerd and BuildKit units inside a running Colima VM. macOS
    /// only.
    pub fn start_runtime_units(&self, profile: &str) -> Result<(), ColimaError> {
        require_macos_host(self.host_os(), "colima runtime unit start")?;
        validate_profile_name(profile)?;
        self.start_runtime_units_detail(profile)
            .map_err(|detail| ColimaError::Refused {
                operation: "Colima runtime unit start",
                message: detail,
            })
    }

    fn acquire_profile_lock_for_ensure(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
    ) -> Result<EnsureProfileLock, ColimaError> {
        let Some(lock_dir) = self.lock_dir() else {
            return Ok(EnsureProfileLock::Shared(None));
        };
        let wants_migration = advice_mode == ColimaAdviceMode::Interactive
            && self.managed_profile(profile).is_some()
            && self.profile_mount_inotify(profile) == Some(true);
        if wants_migration || self.drift(profile).is_some() {
            if let Some(lock) = ProfileLock::try_acquire_exclusive(lock_dir, profile)? {
                return Ok(EnsureProfileLock::Exclusive(lock));
            }
        }
        let lock = ProfileLock::acquire_shared(lock_dir, profile)?;
        Ok(EnsureProfileLock::Shared(Some(lock)))
    }

    fn ensure_colima_profile_running_inner(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        advice_mode: ColimaAdviceMode,
    ) -> Result<(ColimaProfileAction, Vec<String>, ColimaProfileBringupGuard), ColimaError> {
        match self.acquire_profile_lock_for_ensure(profile, advice_mode)? {
            EnsureProfileLock::Exclusive(lock) => {
                let (action, warnings) =
                    self.ensure_profile_under_lock(profile, explicit_disk_gib, advice_mode, true)?;
                let shared = lock.downgrade_to_shared()?;
                Ok((action, warnings, shared.into_guard()))
            }
            EnsureProfileLock::Shared(lock) => {
                let (action, warnings) =
                    self.ensure_profile_under_lock(profile, explicit_disk_gib, advice_mode, false)?;
                let guard =
                    lock.map_or_else(ColimaProfileBringupGuard::empty, ProfileLock::into_guard);
                Ok((action, warnings, guard))
            }
        }
    }

    fn ensure_profile_under_lock(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        advice_mode: ColimaAdviceMode,
        exclusive_held: bool,
    ) -> Result<(ColimaProfileAction, Vec<String>), ColimaError> {
        if self.colima_is_running_for_start(profile, advice_mode)? {
            return self.ensure_running_profile_ready(
                profile,
                explicit_disk_gib,
                advice_mode,
                exclusive_held,
            );
        }
        let exists = self.colima_profile_exists(profile);
        if self.managed_profile(profile).is_some() {
            let action = if exists {
                ColimaProfileAction::Started
            } else {
                ColimaProfileAction::Created
            };
            let (action, warnings) =
                self.start_managed_colima_profile(profile, explicit_disk_gib, action, advice_mode)?;
            Ok((action, warnings))
        } else if exists {
            self.start_unmanaged_colima_profile(profile, advice_mode)
        } else {
            Err(ColimaError::Refused {
                operation: "colima start",
                message: format!(
                    "Colima profile `{profile}` does not exist and is not declared as managed; Barge never creates or rewrites an unmanaged profile"
                ),
            })
        }
    }

    /// Whether `colima list` knows the profile at all. An inventory that cannot
    /// be read is not proof of absence, so it takes the stopped-profile start
    /// path.
    fn colima_profile_exists(&self, profile: &str) -> bool {
        let Ok(entries) = self.list_profiles() else {
            return true;
        };
        entries.into_iter().any(|entry| entry.name == profile)
    }

    fn profile_entry(&self, profile: &str) -> Option<ColimaProfileEntry> {
        self.list_profiles()
            .ok()?
            .into_iter()
            .find(|entry| entry.name == profile)
    }

    fn ensure_running_profile_ready(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        advice_mode: ColimaAdviceMode,
        exclusive_held: bool,
    ) -> Result<(ColimaProfileAction, Vec<String>), ColimaError> {
        let (action, warnings) = self.reconcile_running_profile_config(
            profile,
            explicit_disk_gib,
            advice_mode,
            exclusive_held,
        )?;
        if action == ColimaProfileAction::Started {
            return Ok((action, warnings));
        }
        if let Some(resources) = self.resources(profile, explicit_disk_gib) {
            if let Some(entry) = self.profile_entry(profile) {
                let planned_bytes = resources.memory_gib.saturating_mul(BYTES_PER_GIB);
                if entry.memory < planned_bytes {
                    let actual_gib = (entry.memory / BYTES_PER_GIB).max(1);
                    let detail = warnings.join("\n");
                    return Err(ColimaError::Refused {
                        operation: "Colima profile resources",
                        message: format!(
                            "Colima profile `{profile}` is running with {actual_gib}GiB RAM (requires {planned_gib}GiB); {} did not restart it. Restart it deliberately with `colima restart {profile}`.\n{detail}",
                            self.caller_name(),
                            planned_gib = resources.memory_gib
                        ),
                    });
                }
            }
        }
        ensure_running_profile_runtime_ready(
            self.caller_name(),
            profile,
            COLIMA_RUNNING_PROFILE_GRACE,
            advice_mode,
            |timeout| self.wait_for_runtime_ready_detail(profile, timeout),
            || self.start_runtime_units_detail(profile),
        )?;
        Ok((action, warnings))
    }

    fn reconcile_running_profile_config(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        advice_mode: ColimaAdviceMode,
        exclusive_held: bool,
    ) -> Result<(ColimaProfileAction, Vec<String>), ColimaError> {
        let drift = self.drift(profile);
        // Both the ordinary merge and migration prepare would replace these
        // mounts. Leave the guest paths intact until the caller can review them.
        if let Some(drift @ ManagedColimaProfileDrift::MountsUnreadable) = drift {
            return Ok((ColimaProfileAction::Reused, vec![drift.warning(profile)]));
        }
        let mut warnings = Vec::new();
        let migration = self.maybe_migrate_running_profile_mount_inotify(
            profile,
            explicit_disk_gib,
            advice_mode,
            exclusive_held,
        )?;
        if migration == MountInotifyMigration::Migrated {
            return Ok((ColimaProfileAction::Started, warnings));
        }
        if let MountInotifyMigration::Deferred(reason) = migration {
            warnings.push(format!(
                "Colima profile `{profile}` is still running with global mountInotify: true; deferring migration {reason}"
            ));
        }
        if let Some(drift) = drift {
            // While mountInotify is live, writing false without a restart hides
            // the drift from later callers. A held shared lock or failed idle
            // check also leaves the file as it was.
            let disposition = if migration.is_deferred() {
                "leaving colima.yaml untouched while mountInotify migration is deferred".to_owned()
            } else if let Some(reason) = self.profile_change_blocker(profile, exclusive_held) {
                format!("leaving colima.yaml untouched {reason}")
            } else {
                match self.prepare(profile, explicit_disk_gib) {
                    Ok(()) => "managed settings written to colima.yaml".to_owned(),
                    Err(error) => format!("failed to write managed config: {error}"),
                }
            };
            warnings.push(format!("{} ({disposition})", drift.warning(profile)));
        }
        Ok((ColimaProfileAction::Reused, warnings))
    }

    /// Migrate an already-running managed Colima profile away from global
    /// `mountInotify: true` only when running interactively, holding the
    /// exclusive profile lifecycle lock, and zero containers are active on that
    /// profile. Automated callers, concurrent bring-ups, and profiles with
    /// running containers (or unreadable container lists) defer migration and
    /// leave `colima.yaml` and the VM untouched.
    fn maybe_migrate_running_profile_mount_inotify(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        advice_mode: ColimaAdviceMode,
        exclusive_held: bool,
    ) -> Result<MountInotifyMigration, ColimaError> {
        if self.managed_profile(profile).is_none()
            || self.profile_mount_inotify(profile) != Some(true)
        {
            return Ok(MountInotifyMigration::NotNeeded);
        }
        if advice_mode == ColimaAdviceMode::Automated {
            return Ok(MountInotifyMigration::Deferred("in automated mode"));
        }
        if let Some(reason) = self.profile_change_blocker(profile, exclusive_held) {
            return Ok(MountInotifyMigration::Deferred(reason));
        }
        self.stop_profile_under_lock(profile)?;
        self.start_managed_colima_profile(
            profile,
            explicit_disk_gib,
            ColimaProfileAction::Started,
            advice_mode,
        )?;
        Ok(MountInotifyMigration::Migrated)
    }

    fn profile_change_blocker(&self, profile: &str, exclusive_held: bool) -> Option<&'static str> {
        if self.lock_dir().is_none() {
            Some("without a configured lifecycle lock")
        } else if !exclusive_held {
            Some("while another container bring-up is active")
        } else if self.profile_has_running_containers(profile) {
            Some("while containers are running or their state is unknown")
        } else {
            None
        }
    }

    /// Returns `true` when at least one container is running on `profile`, or
    /// when listing fails (fail-safe so active stacks are never interrupted).
    fn profile_has_running_containers(&self, profile: &str) -> bool {
        let mut command = self.colima_command();
        command.args(colima_nerdctl_args(profile, &["ps", "-q"]));
        match run_capture(
            command,
            "Colima running container check",
            COLIMA_RUNTIME_PROBE_TIMEOUT,
        ) {
            Ok(output) => String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| !line.trim().is_empty()),
            Err(_) => true,
        }
    }

    fn start_managed_colima_profile(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        action: ColimaProfileAction,
        advice_mode: ColimaAdviceMode,
    ) -> Result<(ColimaProfileAction, Vec<String>), ColimaError> {
        self.prepare(profile, explicit_disk_gib)?;
        let spec = self.start_command(profile, explicit_disk_gib);
        let command = self.colima_start_process(&spec);
        // A profile that does not exist pays for its first VM image and boot.
        let start_timeout = if action == ColimaProfileAction::Created {
            COLIMA_CREATE_TIMEOUT
        } else {
            self.start_timeout()
        };
        let warning =
            self.run_colima_start(profile, command, spec.label, start_timeout, advice_mode)?;
        self.wait_for_runtime_ready(profile, COLIMA_RUNTIME_READY_TIMEOUT)?;
        Ok((action, warning.into_iter().collect()))
    }

    /// Start an existing, stopped unmanaged profile without any configuration
    /// flags (`--runtime`, `--ssh-agent`, `--dns`, resources, or platform
    /// overrides), with `--save-config=false` so Colima's pre-run hook does
    /// not rewrite `colima.yaml` (Colima defaults `--save-config` to true),
    /// and without calling `prepare`.
    fn start_unmanaged_colima_profile(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
    ) -> Result<(ColimaProfileAction, Vec<String>), ColimaError> {
        let mut command = self.colima_command();
        command.args(["start", "--profile", profile, "--save-config=false"]);
        configure_colima_start_with_home(&mut command, self.start_home());
        let warning = self.run_colima_start(
            profile,
            command,
            "colima start",
            self.start_timeout(),
            advice_mode,
        )?;
        self.wait_for_runtime_ready(profile, COLIMA_RUNTIME_READY_TIMEOUT)?;
        Ok((ColimaProfileAction::Started, warning.into_iter().collect()))
    }

    fn run_colima_start(
        &self,
        profile: &str,
        command: Command,
        operation: &'static str,
        timeout: Duration,
        advice_mode: ColimaAdviceMode,
    ) -> Result<Option<String>, ColimaError> {
        match run_capture_raw(command, operation, timeout) {
            Ok(_) => Ok(None),
            // The VM is up but DEGRADED and containerd never started. Recover it
            // in place rather than failing the bring-up.
            Err(RawRunError::Failed(failure)) if is_degraded_ssh_auth_start_failure(&failure) => {
                self.recover_degraded_colima_start(profile, advice_mode)?;
                Ok(None)
            }
            Err(RawRunError::Failed(failure)) => Err(failure.into_public_error()),
            Err(RawRunError::Other(ColimaError::Timeout { .. })) => {
                self.recover_timed_out_colima_start(profile, timeout, advice_mode)
            }
            Err(RawRunError::Other(error)) => Err(error),
        }
    }

    fn recover_timed_out_colima_start(
        &self,
        profile: &str,
        timeout: Duration,
        advice_mode: ColimaAdviceMode,
    ) -> Result<Option<String>, ColimaError> {
        let status = self.profile_status_after_start_timeout(profile);
        let (status_label, detail) = match status {
            StartTimeoutProfileStatus::Running => {
                return Ok(Some(format!(
                    "colima start timed out after {}; profile `{profile}` is running; continuing with runtime readiness checks",
                    format_timeout_duration(timeout)
                )));
            }
            StartTimeoutProfileStatus::Stopped => ("stopped", ""),
            StartTimeoutProfileStatus::Broken => ("broken", ""),
            StartTimeoutProfileStatus::Unknown => ("unknown", "; status probe was inconclusive"),
        };
        Err(ColimaError::Refused {
            operation: "colima start",
            message: format!(
                "start command timed out after {}; profile `{profile}` status is {status_label}{detail}. {}",
                format_timeout_duration(timeout),
                colima_profile_recovery_advice(profile, advice_mode)
            ),
        })
    }

    fn profile_status_after_start_timeout(&self, profile: &str) -> StartTimeoutProfileStatus {
        let Ok(output) = self.colima_status_output(profile, None) else {
            return StartTimeoutProfileStatus::Unknown;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
        if combined.lines().any(|line| {
            let line = line.trim();
            line == "broken"
                || line.starts_with("broken:")
                || line.contains("profile is broken")
                || line.contains("status: broken")
                || line.contains("status=broken")
                || line.contains("state: broken")
                || line.contains("state=broken")
        }) {
            return StartTimeoutProfileStatus::Broken;
        }
        match classify_colima_observation(output.status.success(), &stdout, &stderr) {
            ColimaObservation::Running => StartTimeoutProfileStatus::Running,
            ColimaObservation::Stopped => StartTimeoutProfileStatus::Stopped,
            ColimaObservation::Unavailable => StartTimeoutProfileStatus::Unknown,
        }
    }

    fn recover_degraded_colima_start(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
    ) -> Result<(), ColimaError> {
        recover_degraded_ssh_auth_start(
            self.caller_name(),
            profile,
            advice_mode,
            || self.repair_ssh_agent_symlink(profile),
            |timeout| self.wait_for_runtime_ready_detail(profile, timeout),
            || self.start_runtime_units_detail(profile),
        )
    }

    /// Establish whether `profile` is running or definitively stopped before
    /// any `prepare` or `start`. Unknown or ambiguous status refuses rather
    /// than assuming stopped, so a live profile can never have its `colima.yaml`
    /// rewritten while status probing is failing.
    fn colima_is_running_for_start(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
    ) -> Result<bool, ColimaError> {
        let output = self.colima_status_output(profile, None)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && colima_output_looks_like_runtime_state_loss(&stdout, &stderr)
            && self
                .profile_entry(profile)
                .is_some_and(|entry| entry.status.eq_ignore_ascii_case("running"))
        {
            return Err(ColimaError::Refused {
                operation: "colima status",
                message: format!(
                    "Colima profile `{profile}` is running with an empty runtime record. {}",
                    colima_profile_recovery_advice(profile, advice_mode)
                ),
            });
        }
        match classify_colima_observation(output.status.success(), &stdout, &stderr) {
            ColimaObservation::Running => Ok(true),
            ColimaObservation::Stopped => Ok(false),
            ColimaObservation::Unavailable => {
                // Status probe was inconclusive. Only proceed to start if
                // `colima list` positively confirms the profile is explicitly
                // `Stopped` or absent; refuse `Running`, transitional, or
                // unrecognized inventory states so a live or starting profile
                // can never have its config rewritten.
                match self.list_profiles() {
                    Ok(entries) => match entries.into_iter().find(|entry| entry.name == profile) {
                        None => Ok(false),
                        Some(entry) if entry.status.eq_ignore_ascii_case("stopped") => Ok(false),
                        Some(entry) => {
                            let state_label = if entry.status.eq_ignore_ascii_case("running") {
                                "running"
                            } else if entry.status.eq_ignore_ascii_case("starting") {
                                "starting"
                            } else if entry.status.eq_ignore_ascii_case("stopping") {
                                "stopping"
                            } else {
                                "an unrecognized state"
                            };
                            Err(ColimaError::Refused {
                                operation: "colima status",
                                message: format!(
                                    "Colima profile `{profile}` status probe was unavailable and inventory reported {state_label} (not stopped); refusing to prepare or start. {}",
                                    colima_profile_recovery_advice(profile, advice_mode)
                                ),
                            })
                        }
                    },
                    Err(_) => Err(ColimaError::Refused {
                        operation: "colima status",
                        message: format!(
                            "Colima profile `{profile}` status is unknown (both status and list probes failed); refusing to prepare or start. {}",
                            colima_profile_recovery_advice(profile, advice_mode)
                        ),
                    }),
                }
            }
        }
    }

    pub(super) fn colima_status_output(
        &self,
        profile: &str,
        deadline: Option<Instant>,
    ) -> Result<Output, ColimaError> {
        let cmd = colima_status_command(profile);
        let mut command = self.colima_command();
        command.args(&cmd.args);
        run_capture_allow_failure_with_deadline(command, cmd.label, deadline)
    }

    fn probe_colima_runtime(&self, profile: &str, timeout: Duration) -> Result<(), String> {
        let per_probe_timeout = if timeout.is_zero() {
            Duration::ZERO
        } else {
            (timeout / 2)
                .max(Duration::from_millis(1))
                .min(timeout)
                .min(COLIMA_RUNTIME_PROBE_TIMEOUT)
        };
        self.run_readiness_command(
            &colima_runtime_probe_args(profile),
            "Colima containerd readiness probe",
            per_probe_timeout,
        )?;
        self.run_readiness_command(
            &colima_buildkit_probe_args(profile),
            "Colima BuildKit readiness probe",
            per_probe_timeout,
        )
    }

    fn run_readiness_command(
        &self,
        args: &[OsString],
        label: &'static str,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut command = self.colima_command();
        command.args(args);
        run_capture(command, label, timeout)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn wait_for_runtime_ready_detail(
        &self,
        profile: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        wait_for_runtime_readiness(
            timeout,
            COLIMA_RUNTIME_PROBE_INTERVAL,
            |probe_timeout| self.probe_colima_runtime(profile, probe_timeout),
            thread::sleep,
        )
    }

    fn start_runtime_units_detail(&self, profile: &str) -> Result<(), String> {
        let mut command = self.colima_command();
        command.args([
            "ssh",
            "--profile",
            profile,
            "--",
            "sudo",
            "-n",
            "systemctl",
            "start",
            "containerd",
            "buildkit",
        ]);
        run_capture(
            command,
            "Colima runtime unit start",
            COLIMA_UNIT_START_TIMEOUT,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }
}

/// `colima start` exits `DEGRADED` when the forwarded SSH-agent boot hook runs
/// before `/run/host-services` exists. The VM stays up, containerd never starts,
/// and the start aborts. Its output names that socket.
pub(super) fn is_degraded_ssh_auth_start_failure(failure: &CapturedCommandFailure) -> bool {
    let output = format!("{}\n{}", failure.stdout, failure.stderr);
    output.contains("DEGRADED") && output.contains("ssh-auth.sock")
}

/// Recover a `DEGRADED` start inside the running VM: repair the forwarded agent
/// symlink, then start containerd and BuildKit. The VM is never stopped or
/// restarted.
pub(super) fn recover_degraded_ssh_auth_start(
    caller: &str,
    profile: &str,
    advice_mode: ColimaAdviceMode,
    mut repair: impl FnMut() -> Result<SshAgentSymlinkRepair, ColimaError>,
    mut wait_for_runtime: impl FnMut(Duration) -> Result<(), String>,
    mut start_units: impl FnMut() -> Result<(), String>,
) -> Result<(), ColimaError> {
    match repair() {
        Ok(SshAgentSymlinkRepair::Repaired { .. } | SshAgentSymlinkRepair::AlreadyLive) => {
            // A repaired or already-live socket means the guest is usable: the
            // DEGRADED exit came from a boot race that has settled. Continue to
            // unit readiness.
        }
        Ok(SshAgentSymlinkRepair::NoLiveAgent) => {
            return Err(degraded_start_refusal(
                caller,
                profile,
                "no live forwarded SSH-agent socket exists in the VM to link",
                advice_mode,
            ));
        }
        Ok(SshAgentSymlinkRepair::Foreign) => {
            return Err(degraded_start_refusal(
                caller,
                profile,
                "/run/host-services/ssh-auth.sock is a regular file or directory, which Barge never replaces",
                advice_mode,
            ));
        }
        Ok(SshAgentSymlinkRepair::Failed) => {
            return Err(degraded_start_refusal(
                caller,
                profile,
                "the symlink repair did not produce a live socket",
                advice_mode,
            ));
        }
        Err(error) => {
            return Err(degraded_start_refusal(
                caller,
                profile,
                &format!("symlink repair: {error}"),
                advice_mode,
            ));
        }
    }
    // The aborted start never reached containerd, so units start first. The
    // start is idempotent when they are already running.
    if let Err(start_error) = start_units() {
        return Err(degraded_start_refusal(
            caller,
            profile,
            &format!("unit start: {start_error}"),
            advice_mode,
        ));
    }
    wait_for_runtime(COLIMA_RUNTIME_READY_TIMEOUT).map_err(|error| {
        degraded_start_refusal(
            caller,
            profile,
            &format!("runtime probe: {error}"),
            advice_mode,
        )
    })
}

fn degraded_start_refusal(
    caller: &str,
    profile: &str,
    detail: &str,
    advice_mode: ColimaAdviceMode,
) -> ColimaError {
    ColimaError::Refused {
        operation: "Colima start",
        message: format!(
            "Colima profile `{profile}` exited DEGRADED on the forwarded SSH-agent socket and did not recover in place\n{detail}\n{caller} did not stop or restart the profile because that stops every stack on it.\nnext: retry, {}",
            operator_recovery_advice(profile, advice_mode)
        ),
    }
}

fn operator_recovery_advice(profile: &str, advice_mode: ColimaAdviceMode) -> String {
    match advice_mode {
        ColimaAdviceMode::Interactive => format!(
            "restart this profile deliberately with `colima stop --profile {profile} && colima start --profile {profile}`"
        ),
        ColimaAdviceMode::Automated => {
            colima_profile_recovery_advice(profile, ColimaAdviceMode::Automated)
        }
    }
}

pub(super) fn ensure_running_profile_runtime_ready(
    caller: &str,
    profile: &str,
    grace: Duration,
    advice_mode: ColimaAdviceMode,
    mut wait_for_runtime: impl FnMut(Duration) -> Result<(), String>,
    mut start_units: impl FnMut() -> Result<(), String>,
) -> Result<bool, ColimaError> {
    match wait_for_runtime(grace) {
        Ok(()) => Ok(false),
        Err(readiness_error) => {
            // A VM restarted outside Colima's boot provisioning can come back
            // Running with containerd and BuildKit stopped. Starting those
            // units inside the profile recovers it without touching the VM or
            // any other profile. Stopping or restarting the VM is a host-wide
            // effect no bring-up may take on its own: when the units still do
            // not come up, refuse and name the operator path.
            match start_units() {
                Ok(()) => match wait_for_runtime(COLIMA_UNIT_START_TIMEOUT) {
                    Ok(()) => Ok(true),
                    Err(probe_error) => Err(runtime_unit_start_refusal(
                        caller,
                        profile,
                        &readiness_error,
                        None,
                        &probe_error,
                        advice_mode,
                    )),
                },
                Err(start_error) => Err(runtime_unit_start_refusal(
                    caller,
                    profile,
                    &readiness_error,
                    Some(&start_error),
                    "not retried: the unit start itself failed",
                    advice_mode,
                )),
            }
        }
    }
}

fn runtime_unit_start_refusal(
    caller: &str,
    profile: &str,
    readiness_error: &str,
    start_error: Option<&str>,
    probe_error: &str,
    advice_mode: ColimaAdviceMode,
) -> ColimaError {
    let start = start_error
        .map(|error| format!("\nunit start: {error}"))
        .unwrap_or_default();
    ColimaError::Refused {
        operation: "Colima runtime readiness",
        message: format!(
            "Colima profile `{profile}` is running but containerd/BuildKit are not ready\nStarting those units inside the VM did not recover them within {}s; {caller} did not stop or restart the profile because that stops every stack on it.\nfirst readiness probe: {readiness_error}{start}\nruntime probe after unit start: {probe_error}\nnext: retry, {}",
            COLIMA_UNIT_START_TIMEOUT.as_secs(),
            operator_recovery_advice(profile, advice_mode),
        ),
    }
}

pub(super) fn wait_for_runtime_readiness(
    timeout: Duration,
    interval: Duration,
    mut probe: impl FnMut(Duration) -> Result<(), String>,
    mut pause: impl FnMut(Duration),
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let mut last_error = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match probe(remaining) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        pause(interval.min(remaining));
    }
    Err(format!(
        "Colima containerd and BuildKit did not become ready within {}; last runtime probe: {}",
        format_timeout_duration(timeout),
        last_error.as_deref().unwrap_or("no probe completed")
    ))
}

pub(super) enum RawRunError {
    Failed(CapturedCommandFailure),
    Other(ColimaError),
}

impl RawRunError {
    pub(super) fn into_public_error(self) -> ColimaError {
        match self {
            Self::Failed(failure) => failure.into_public_error(),
            Self::Other(error) => error,
        }
    }
}

pub(super) fn run_capture_raw(
    command: Command,
    operation: &'static str,
    timeout: Duration,
) -> Result<Output, RawRunError> {
    let output = Invocation::new(command, operation, timeout)
        .output()
        .map_err(|error| match error {
            Error::Deadline(op) => RawRunError::Other(ColimaError::Timeout {
                operation: op,
                timeout,
            }),
            other => RawRunError::Other(ColimaError::Engine(other)),
        })?;
    if !output.status.success() {
        return Err(RawRunError::Failed(CapturedCommandFailure {
            operation,
            code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }));
    }
    Ok(output)
}

pub(super) fn run_capture(
    command: Command,
    operation: &'static str,
    timeout: Duration,
) -> Result<Output, ColimaError> {
    run_capture_raw(command, operation, timeout).map_err(RawRunError::into_public_error)
}

fn run_capture_allow_failure_with_deadline(
    command: Command,
    operation: &'static str,
    deadline: Option<Instant>,
) -> Result<Output, ColimaError> {
    let timeout = match deadline {
        Some(limit) => {
            let remaining = limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ColimaError::Timeout {
                    operation,
                    timeout: Duration::ZERO,
                });
            }
            remaining
        }
        None => COLIMA_STATUS_TIMEOUT,
    };
    Invocation::new(command, operation, timeout)
        .output()
        .map_err(|error| match error {
            Error::Deadline(op) => ColimaError::Timeout {
                operation: op,
                timeout,
            },
            other => ColimaError::Engine(other),
        })
}
