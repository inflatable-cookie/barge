//! Reading Colima's status and inventory answers, and the drift and notice
//! lines a caller shows about a managed profile.

/// Whether Colima's status output says the profile is running. "not running"
/// wins over a stray "running" elsewhere in the output.
pub fn parse_colima_running(stdout: &str, stderr: &str) -> bool {
    let stdout_lower = stdout.to_ascii_lowercase();
    let stderr_lower = stderr.to_ascii_lowercase();
    if stdout_lower.contains("not running") || stderr_lower.contains("not running") {
        return false;
    }
    stdout_lower.contains("running") || stderr_lower.contains("running")
}

/// What a Colima status probe observed. A failed or unparsable probe is
/// `Unavailable`, not `Stopped`, so a status probe never reads as a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColimaObservation {
    /// The profile is running.
    Running,
    /// The profile is stopped or does not exist.
    Stopped,
    /// The probe could not tell.
    Unavailable,
}

/// A status observation with diagnostics when classification is unavailable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColimaObservationDetail {
    /// The profile is running.
    Running,
    /// The profile is stopped or does not exist.
    Stopped,
    /// The probe could not tell.
    Unavailable { detail: String },
}

/// Health of a profile, combining the inventory row with Colima's own probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColimaProfileState {
    /// Running, and the probe and SSH agree it is reachable.
    RunningReachable,
    /// Running, but the probe or SSH says it is not reachable.
    RunningUnreachable,
    /// Listed as stopped.
    Stopped,
    /// Not in the inventory.
    Missing,
    /// The inventory itself could not be read, so the daemon is down.
    DaemonDown,
}

/// Classify the inventory row together with Colima's status probe. A failed
/// probe is distinct from a profile the inventory says is stopped.
pub fn classify_colima_profile_state(
    list_succeeded: bool,
    listed_status: Option<&str>,
    status_succeeded: bool,
    ssh_reachable: Option<bool>,
) -> ColimaProfileState {
    if !list_succeeded {
        return ColimaProfileState::DaemonDown;
    }
    let Some(status) = listed_status else {
        return ColimaProfileState::Missing;
    };
    if status.eq_ignore_ascii_case("running") {
        if status_succeeded && ssh_reachable != Some(false) {
            ColimaProfileState::RunningReachable
        } else {
            ColimaProfileState::RunningUnreachable
        }
    } else {
        ColimaProfileState::Stopped
    }
}

/// Classify one status capture without treating unknown output as stopped.
pub fn classify_colima_observation(success: bool, stdout: &str, stderr: &str) -> ColimaObservation {
    if parse_colima_running(stdout, stderr) {
        return ColimaObservation::Running;
    }
    if colima_output_is_explicitly_stopped(stdout, stderr)
        || (success && stdout.trim().is_empty() && stderr.trim().is_empty())
    {
        return ColimaObservation::Stopped;
    }
    ColimaObservation::Unavailable
}

fn colima_output_is_explicitly_stopped(stdout: &str, stderr: &str) -> bool {
    let stdout_lower = stdout.to_ascii_lowercase();
    let stderr_lower = stderr.to_ascii_lowercase();
    stdout_lower.contains("not running")
        || stderr_lower.contains("not running")
        || stdout_lower.contains("stopped")
        || stderr_lower.contains("stopped")
        || stdout_lower.contains("profile does not exist")
        || stderr_lower.contains("profile does not exist")
}

/// A difference from the managed settings or a mount list Barge cannot compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ManagedColimaProfileDrift {
    /// SSH agent forwarding is disabled, so agent-socket bind mounts land on a
    /// path the VM does not provide.
    SshAgentForwardingDisabled,
    /// The config has less memory than the managed plan needs.
    MemoryBelowPlan {
        /// Memory the config records.
        actual_gib: u64,
        /// Memory the plan requires.
        planned_gib: u64,
    },
    /// The config's mounts differ from the caller's explicit mount list.
    MountsDiffer,
    /// The config's mounts cannot be compared to the caller's explicit list.
    MountsUnreadable,
}

impl ManagedColimaProfileDrift {
    /// One line naming the profile, the drift and the operator's next step.
    pub fn warning(self, profile: &str) -> String {
        match self {
            Self::SshAgentForwardingDisabled => format!(
                "Colima profile `{profile}` is running without SSH agent forwarding, so SSH agent sockets bound into its containers will not reach the host agent. Restarting stops every stack on the profile. Restart it deliberately with `colima restart {profile}`."
            ),
            Self::MemoryBelowPlan {
                actual_gib,
                planned_gib,
            } => format!(
                "Colima profile `{profile}` is running with {actual_gib}GiB RAM. Its managed plan requires {planned_gib}GiB. Restart it deliberately with `colima restart {profile}`."
            ),
            Self::MountsDiffer => format!(
                "Colima profile `{profile}` has mounts that differ from its managed plan. Apply the desired mounts with a deliberate `colima restart {profile}` after updating the config."
            ),
            Self::MountsUnreadable => format!(
                "Barge could not compare the mounts in colima.yaml for Colima profile `{profile}` with the declared list. Review the mount entries before updating the profile."
            ),
        }
    }
}

/// One line for a profile this build has to create: first use, or it was deleted.
pub fn colima_profile_creation_notice(profile: &str) -> String {
    format!("creating Colima profile `{profile}` (first use, or it was deleted)")
}

/// One line naming what a deleted profile took with it, after the replacement
/// is created with its managed settings.
pub fn colima_profile_recreated_notice(profile: &str) -> String {
    format!(
        "Colima profile `{profile}` created with its managed settings; anything the deleted profile held - containers, images and volumes - is gone"
    )
}

/// One line for a profile that exists but is stopped.
pub fn colima_profile_start_notice(profile: &str) -> String {
    format!("starting Colima profile `{profile}` with its managed settings")
}
