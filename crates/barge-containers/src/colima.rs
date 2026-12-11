//! Manage Colima profiles from a standalone library on macOS.
//!
//! Build a [`Colima`] handle from the caller's configuration and register each
//! [`ManagedProfile`]. For callers sharing profiles with an existing tool, pass
//! its exact lock directory to [`Colima::with_lock_dir`]. Keep the guard from
//! [`Colima::ensure_profile_running`] through workload activation so lifecycle
//! changes cannot race a cooperating caller's bring-up.
//!
//! Use [`Colima::observe`] for status, [`Colima::stop_profile`] for a graceful
//! stop, and [`Colima::recover_profile`] or [`Colima::reset_profile`] for
//! explicit repair. After teardown, the caller may invoke
//! [`Colima::release_virtiofs_references_after_teardown`] or
//! [`Colima::prune_health_check_pidfiles`]. Pure config reads and plans are
//! portable. Lifecycle operations need neither Barge state nor a daemon.
//!
//! ```no_run
//! use barge_containers::colima::{
//!     colima_home_from_env, Colima, ColimaAdviceMode, GibRange, ManagedProfile,
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let home = colima_home_from_env().ok_or("set COLIMA_HOME or HOME")?;
//! let lock_dir = home.join(".workspace-profile-locks");
//! let profile = ManagedProfile::new("workspace", GibRange::new(4, 8),
//!     GibRange::new(4, 8), 100, "# workspace-swap");
//! let colima = Colima::new(home, "containerd")
//!     .with_lock_dir(lock_dir)
//!     .with_managed(profile)?;
//! let (report, _bringup_guard) =
//!     colima.ensure_profile_running("workspace", None, ColimaAdviceMode::Automated)?;
//! for warning in report.warnings {
//!     eprintln!("{warning}");
//! }
//! // Keep _bringup_guard in scope while starting the workload.
//! # Ok(())
//! # }
//! ```

#[cfg(any(target_os = "macos", test, feature = "testing"))]
mod cleanup;
mod command;
mod config;
mod guest;
mod lock;
mod pidfiles;
mod plan;
mod recovery;
mod runtime;
mod ssh_agent;
mod state;
#[cfg(any(target_os = "macos", test))]
mod virtiofs;

#[cfg(test)]
#[path = "colima/runtime_tests.rs"]
mod runtime_tests;
#[cfg(test)]
#[path = "colima/ssh_agent_tests.rs"]
mod ssh_agent_tests;
#[cfg(test)]
#[path = "colima/tests.rs"]
mod tests;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{Error, Invocation};

pub use command::{
    colima_status_command, colima_stop_command, configure_colima_start, CommandSpec,
};
pub use config::{
    colima_profile_mount_inotify_in_config, colima_profile_mounts_in_config, ColimaProfileMount,
};
pub use guest::CACHE_DROP_TIMEOUT;
pub use lock::{colima_profile_lock_path, ColimaProfileBringupGuard};
pub use pidfiles::{
    HealthCheckPidFilePrune, HEALTHCHECK_PIDFILE_PATTERN, HEALTHCHECK_PIDFILE_STALE_MINUTES,
    HEALTHCHECK_TASK_ROOT,
};
pub use plan::{ColimaResourcePlan, GibRange, ManagedProfile};
pub use recovery::{ColimaRecoveryPhase, ColimaRecoveryProgress, ColimaRecoveryReport};
pub use runtime::{
    colima_buildkit_probe_args, colima_output_looks_like_runtime_state_loss,
    colima_profile_force_stop_advice, colima_profile_force_stop_advice_for,
    colima_profile_recovery_advice, colima_runtime_probe_args, format_timeout_duration,
    nerdctl_profile_names_for_all_states, parse_colima_profiles, running_nerdctl_profile_names,
    CallerContext, ColimaAdviceMode, ColimaEnsureReport, ColimaError, ColimaProfileEntry,
    ColimaProfileInfo, COLIMA_CREATE_TIMEOUT, COLIMA_RUNNING_PROFILE_GRACE,
    COLIMA_RUNTIME_PROBE_INTERVAL, COLIMA_RUNTIME_PROBE_TIMEOUT, COLIMA_RUNTIME_READY_TIMEOUT,
    COLIMA_START_TIMEOUT, COLIMA_STATUS_TIMEOUT, COLIMA_STOP_TIMEOUT, COLIMA_UNIT_START_TIMEOUT,
};
pub use ssh_agent::{
    classify_ssh_agent_probe_output, classify_ssh_agent_repair_output,
    compose_service_mounts_host_ssh_agent, ssh_agent_bring_up_decision,
    ssh_agent_bring_up_decision_for, ssh_agent_socket_probe_script, SshAgentSocketHealth,
    SshAgentSocketOutcome, SshAgentSymlinkRepair, FORWARDED_SSH_AGENT_SOCKET,
    SSH_AGENT_PROBE_TIMEOUT, SSH_AGENT_REPAIR_TIMEOUT,
};
pub use state::{
    classify_colima_observation, classify_colima_profile_state, colima_profile_creation_notice,
    colima_profile_recreated_notice, colima_profile_start_notice, parse_colima_running,
    ColimaObservation, ColimaObservationDetail, ColimaProfileState, ManagedColimaProfileDrift,
};

/// The Colima profiles one caller manages, and the start settings every
/// profile shares.
#[derive(Clone, Debug)]
pub struct Colima {
    home: PathBuf,
    host_os: String,
    caller_name: String,
    lima_home: Option<PathBuf>,
    runtime: String,
    program: PathBuf,
    lock_dir: Option<PathBuf>,
    start_home: Option<PathBuf>,
    dns: Vec<String>,
    arch: Option<String>,
    vm_type: Option<String>,
    host_memory_bytes: Option<u64>,
    managed: Vec<ManagedProfile>,
    #[cfg(test)]
    start_timeout_override: Option<Duration>,
}

impl Colima {
    /// Profiles live in `home/<name>`. `runtime` is the engine `colima start`
    /// selects for managed profiles. The lifecycle readiness checks use
    /// containerd and BuildKit.
    pub fn new(home: impl Into<PathBuf>, runtime: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            host_os: std::env::consts::OS.to_owned(),
            caller_name: "Barge".to_owned(),
            lima_home: None,
            runtime: runtime.into(),
            program: PathBuf::from("colima"),
            lock_dir: None,
            start_home: None,
            dns: Vec::new(),
            arch: None,
            vm_type: None,
            host_memory_bytes: None,
            managed: Vec::new(),
            #[cfg(test)]
            start_timeout_override: None,
        }
    }

    /// Override the host platform for fake-runner tests; never use with a real Colima executable.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn with_host_os(mut self, os: impl Into<String>) -> Self {
        self.host_os = os.into();
        self
    }

    fn host_os(&self) -> &str {
        &self.host_os
    }

    /// Set the name used in operator advice. Blank names fall back to Barge.
    #[must_use]
    pub fn with_caller_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.caller_name = if name.trim().is_empty() {
            "Barge".to_owned()
        } else {
            name.trim().to_owned()
        };
        self
    }

    /// Name used in operator advice.
    pub fn caller_name(&self) -> &str {
        &self.caller_name
    }

    /// Directory holding cooperative profile lifecycle lock files. Pass the
    /// same directory as existing callers to coordinate on their lock files.
    /// Without it, locks are skipped and running-profile config changes are
    /// deferred.
    #[must_use]
    pub fn with_lock_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(dir.into());
        self
    }

    /// Set `LIMA_HOME` for Colima commands. Recovery otherwise uses the
    /// inherited `LIMA_HOME` when nonempty, or `<colima_home>/_lima`.
    #[must_use]
    pub fn with_lima_home(mut self, dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        self.lima_home = (!dir.as_os_str().is_empty()).then_some(dir);
        self
    }

    /// Executable path for `colima`. Defaults to `"colima"` on `PATH`.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.program = program.into();
        self
    }

    /// Neutral directory `colima start` runs from. Defaults to `$HOME` when it
    /// is a directory, else `/`.
    #[must_use]
    pub fn with_start_home(mut self, dir: impl Into<PathBuf>) -> Self {
        self.start_home = Some(dir.into());
        self
    }

    /// DNS servers each start passes to the VM.
    #[must_use]
    pub fn with_dns(mut self, servers: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.dns = servers.into_iter().map(Into::into).collect();
        self
    }

    /// VM architecture and type, passed only on macOS and only when set.
    #[must_use]
    pub fn with_platform(mut self, arch: Option<String>, vm_type: Option<String>) -> Self {
        self.arch = arch;
        self.vm_type = vm_type;
        self
    }

    /// Host memory the plans use. Without it, the host is probed.
    #[must_use]
    pub fn with_host_memory_bytes(mut self, bytes: u64) -> Self {
        self.host_memory_bytes = Some(bytes);
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    #[must_use]
    pub(super) fn with_start_timeout_for_tests(mut self, timeout: Duration) -> Self {
        self.start_timeout_override = Some(timeout);
        self
    }

    /// Declare a profile Barge manages. Its name must be one plain path
    /// component and declared once.
    ///
    /// # Errors
    /// Rejects invalid or duplicate names, inverted ranges, an empty swap
    /// marker, and mount paths that Colima's YAML cannot represent.
    pub fn with_managed(mut self, profile: ManagedProfile) -> Result<Self, Error> {
        validate_profile_name(&profile.name)?;
        if profile.memory_gib.min > profile.memory_gib.max
            || profile.swap_gib.min > profile.swap_gib.max
        {
            return Err(Error::InvalidSpec("managed profile range is inverted"));
        }
        if profile.swap_marker.trim().is_empty() {
            return Err(Error::InvalidSpec("managed profile needs a swap marker"));
        }
        if profile
            .mounts
            .iter()
            .flatten()
            .any(|mount| mount.location.to_str().is_none_or(str::is_empty))
        {
            return Err(Error::InvalidSpec(
                "managed mount needs a non-empty UTF-8 path",
            ));
        }
        if self.managed.iter().any(|known| known.name == profile.name) {
            return Err(Error::InvalidSpec("managed profile is declared twice"));
        }
        self.managed.push(profile);
        Ok(self)
    }

    /// The directory that holds every profile's config.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The caller-supplied directory holding profile lifecycle lock files, if
    /// configured.
    pub fn lock_dir(&self) -> Option<&Path> {
        self.lock_dir.as_deref()
    }

    /// The `colima` executable path.
    pub fn program(&self) -> &OsStr {
        self.program.as_os_str()
    }

    pub(super) fn start_home(&self) -> Option<&Path> {
        self.start_home.as_deref()
    }

    pub(crate) fn colima_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.env("COLIMA_HOME", &self.home);
        if let Some(home) = &self.lima_home {
            command.env("LIMA_HOME", home);
        }
        command
    }

    /// The Lima home the profiles' VMs live under: the configured one, else an
    /// inherited non-empty `LIMA_HOME`, else `<colima_home>/_lima`.
    #[cfg(target_os = "macos")]
    pub(super) fn lima_home_dir(&self) -> PathBuf {
        self.lima_home
            .clone()
            .or_else(|| {
                std::env::var_os("LIMA_HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| self.home.join("_lima"))
    }

    /// Refuse a guest operation on a profile the caller did not declare as
    /// managed. Such a profile is never rewritten, migrated, stopped or
    /// maintained by Barge.
    pub(super) fn require_managed(
        &self,
        profile: &str,
        operation: &'static str,
    ) -> Result<(), ColimaError> {
        if self.managed_profile(profile).is_some() {
            return Ok(());
        }
        Err(ColimaError::Refused {
            operation,
            message: format!("profile `{profile}` is not declared as managed"),
        })
    }

    pub(super) fn require_colima_home(&self, operation: &'static str) -> Result<(), ColimaError> {
        // A missing COLIMA_HOME can send Colima to the user's default instance.
        if self.home.is_dir() {
            Ok(())
        } else {
            Err(ColimaError::Refused {
                operation,
                message: "Colima home is not an existing directory".to_owned(),
            })
        }
    }

    fn colima_start_process(&self, spec: &CommandSpec) -> Command {
        let mut command = self.colima_command();
        command.args(&spec.args);
        command::configure_colima_start_with_home(&mut command, self.start_home());
        command
    }

    /// The declared plan for `profile`, if Barge manages it.
    pub fn managed_profile(&self, profile: &str) -> Option<&ManagedProfile> {
        self.managed.iter().find(|known| known.name == profile)
    }

    /// Host memory in bytes: the caller's figure, else the platform's.
    pub fn host_memory_bytes(&self) -> Option<u64> {
        self.host_memory_bytes
            .or_else(plan::detect_host_memory_bytes)
    }

    /// The resource plan for a managed profile. An explicit disk wins over the
    /// configured disk, which wins over the profile's default.
    pub fn resources(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
    ) -> Option<ColimaResourcePlan> {
        self.plan_for(profile, explicit_disk_gib)
            .map(|(_, plan)| plan)
    }

    /// The profile's `colima.yaml`, whether or not the profile is managed.
    pub fn config_path(&self, profile: &str) -> Result<PathBuf, Error> {
        validate_profile_name(profile)?;
        Ok(self.home.join(profile).join("colima.yaml"))
    }

    /// The `colima start` argv. Only a managed profile gets its resource
    /// flags and the disabled inotify daemon. Every profile gets SSH agent
    /// forwarding and the DNS servers.
    pub fn start_command(&self, profile: &str, explicit_disk_gib: Option<u64>) -> CommandSpec {
        let mut args = vec![
            "start".to_owned(),
            "--profile".to_owned(),
            profile.to_owned(),
            "--runtime".to_owned(),
            self.runtime.clone(),
            // Forward the host's SSH agent socket to
            // `/run/host-services/ssh-auth.sock` inside the VM. Without this flag
            // workspace agent-socket bind mounts land on a non-existent source path
            // and Docker autocreates an empty directory in its place, silently
            // breaking `git push` over SSH from inside containers.
            "--ssh-agent".to_owned(),
        ];
        if let Some((managed, plan)) = self.plan_for(profile, explicit_disk_gib) {
            if let Some(cpu) = managed.cpu {
                push_pair(&mut args, "--cpu", cpu.to_string());
            }
            push_pair(&mut args, "--memory", plan.memory_gib.to_string());
            if let Some(disk) = explicit_disk_gib.filter(|value| *value > 0) {
                push_pair(&mut args, "--disk", disk.to_string());
            }
            args.push("--mount-inotify=false".to_owned());
        }
        for server in &self.dns {
            push_pair(&mut args, "--dns", server.clone());
        }
        command::append_platform_overrides(
            &mut args,
            self.host_os(),
            self.arch.as_deref(),
            self.vm_type.as_deref(),
        );
        CommandSpec::colima(args, "colima start", false)
    }

    /// A deadline-bound `colima start` that runs from a neutral directory with
    /// the scratch variables removed. Call [`Colima::prepare`] first so the
    /// profile config is written. macOS only.
    pub fn start_invocation(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        timeout: Duration,
    ) -> Result<Invocation, ColimaError> {
        self.start_invocation_for_os(self.host_os(), profile, explicit_disk_gib, timeout)
    }

    pub(super) fn start_invocation_for_os(
        &self,
        host_os: &str,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        timeout: Duration,
    ) -> Result<Invocation, ColimaError> {
        runtime::require_macos_host(host_os, "colima start")?;
        let spec = self.start_command(profile, explicit_disk_gib);
        let command = self.colima_start_process(&spec);
        Ok(Invocation::new(command, spec.label, timeout))
    }

    fn plan_for(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
    ) -> Option<(&ManagedProfile, ColimaResourcePlan)> {
        let managed = self.managed_profile(profile)?;
        Some((
            managed,
            managed.plan(self.host_memory_bytes(), explicit_disk_gib),
        ))
    }
}

/// Map a bounded invocation's error. A missed deadline is a timeout; anything
/// else is engine I/O.
pub(super) fn invocation_error(
    error: Error,
    operation: &'static str,
    timeout: Duration,
) -> ColimaError {
    match error {
        Error::Deadline(_) => ColimaError::Timeout { operation, timeout },
        other => ColimaError::Engine(other),
    }
}

/// Colima's home directory: `COLIMA_HOME` when set and non-empty, else
/// `$HOME/.colima`.
pub fn colima_home_from_env() -> Option<PathBuf> {
    colima_home_from(std::env::var_os("COLIMA_HOME"), std::env::var_os("HOME"))
}

/// The pure form of [`colima_home_from_env`], for callers that read the
/// environment themselves.
pub fn colima_home_from(colima_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    non_empty(colima_home)
        .map(PathBuf::from)
        .or_else(|| non_empty(home).map(|home| PathBuf::from(home).join(".colima")))
}

fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

fn push_pair(args: &mut Vec<String>, flag: &str, value: String) {
    args.push(flag.to_owned());
    args.push(value);
}

/// A profile name is passed as an argument and joined into a path, so it must
/// be one plain component that cannot read as a flag.
pub(crate) fn validate_profile_name(name: &str) -> Result<(), Error> {
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains(['/', '\\', '\0']);
    if plain {
        Ok(())
    } else {
        Err(Error::InvalidSpec(
            "Colima profile name must be one plain name",
        ))
    }
}
