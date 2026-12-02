//! Colima profile lifecycle for a caller that names its own profiles.
//!
//! The caller declares which profiles Barge manages and supplies their plans.
//! A profile the caller does not declare is only read, never written, migrated
//! or stopped. Commands carry arguments only, never secrets, and every
//! invocation has a deadline.

mod command;
mod config;
mod plan;
mod state;

#[cfg(test)]
#[path = "colima/tests.rs"]
mod tests;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Error, Invocation};

pub use command::{
    colima_status_command, colima_stop_command, configure_colima_start, CommandSpec,
};
pub use config::{colima_profile_mounts_in_config, ColimaProfileMount};
pub use plan::{ColimaResourcePlan, GibRange, ManagedProfile};
pub use state::{
    classify_colima_observation, classify_colima_profile_state, colima_profile_creation_notice,
    colima_profile_recreated_notice, colima_profile_start_notice, parse_colima_running,
    ColimaObservation, ColimaProfileState, ManagedColimaProfileDrift,
};

/// The Colima profiles one caller manages, and the start settings every
/// profile shares.
#[derive(Clone, Debug)]
pub struct Colima {
    home: PathBuf,
    runtime: String,
    dns: Vec<String>,
    arch: Option<String>,
    vm_type: Option<String>,
    host_memory_bytes: Option<u64>,
    managed: Vec<ManagedProfile>,
}

impl Colima {
    /// Profiles live in `home/<name>`. `runtime` is the engine `colima start`
    /// selects. It applies to managed and unmanaged profiles alike.
    pub fn new(home: impl Into<PathBuf>, runtime: impl Into<String>) -> Self {
        Self {
            home: home.into(),
            runtime: runtime.into(),
            dns: Vec::new(),
            arch: None,
            vm_type: None,
            host_memory_bytes: None,
            managed: Vec::new(),
        }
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

    /// Declare a profile Barge manages. Its name must be one plain path
    /// component and declared once.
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
            std::env::consts::OS,
            self.arch.as_deref(),
            self.vm_type.as_deref(),
        );
        CommandSpec::colima(args, "colima start", false)
    }

    /// A deadline-bound `colima start` that runs from a neutral directory with
    /// the scratch variables removed. Call [`Colima::prepare`] first so the
    /// profile config is written.
    pub fn start_invocation(
        &self,
        profile: &str,
        explicit_disk_gib: Option<u64>,
        timeout: Duration,
    ) -> Invocation {
        let spec = self.start_command(profile, explicit_disk_gib);
        let mut command = spec.command();
        configure_colima_start(&mut command);
        Invocation::new(command, spec.label, timeout)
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
fn validate_profile_name(name: &str) -> Result<(), Error> {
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
