//! Preflight and in-place symlink repair for the Colima-forwarded host
//! SSH-agent socket.
//!
//! Colima's `--ssh-agent` flag forwards the host SSH agent to
//! `/run/host-services/ssh-auth.sock` inside the VM (as a symlink to the
//! forwarded socket). On a long-running VM the host agent socket can rotate,
//! leaving that symlink dangling. `nerdctl` then crashes the workspace
//! container at mount setup (`mkdir "/run/host-services/ssh-auth.sock": file
//! exists`), because it cannot bind-mount a dangling-symlink source.
//!
//! The socket lives inside the VM, so the probe and repair run VM-side via
//! `colima ssh`, each bounded by a monotonic deadline.

use std::process::Command;
use std::time::{Duration, Instant};

use super::runtime::{
    colima_profile_recovery_advice, require_macos_host, run_capture, ColimaAdviceMode, ColimaError,
};
use super::{validate_profile_name, Colima};
use crate::Invocation;

/// Path inside the Colima VM where Colima forwards the host SSH-agent socket.
pub const FORWARDED_SSH_AGENT_SOCKET: &str = "/run/host-services/ssh-auth.sock";

/// Bounds one guest SSH-agent probe, so a hung `colima ssh` cannot stall bring-up.
pub const SSH_AGENT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounds the guest repair, a few root-only filesystem commands.
pub const SSH_AGENT_REPAIR_TIMEOUT: Duration = Duration::from_secs(30);

/// Where Colima's forwarder places the host agent socket inside the VM. A repair
/// links the forwarded path to one live socket matching this glob.
const GUEST_FORWARDED_AGENT_GLOB: &str = "/tmp/ssh-*/agent.*";

/// Health of the forwarded SSH-agent socket inside the Colima VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SshAgentSocketHealth {
    /// Source resolves to a live socket — the bind mount will work.
    Healthy,
    /// Source exists but its target is missing or not a socket: stale
    /// forwarding. Mounting it crashes the container runtime.
    Stale,
    /// Source path is absent entirely (forwarding not set up).
    Absent,
    /// Could not determine (probe failed, non-Colima backend, or unsupported);
    /// callers must not block on this verdict.
    Unknown,
}

impl SshAgentSocketHealth {
    /// True when the socket is safe to bind-mount (healthy, or undetermined so
    /// we fall back to current behaviour rather than blocking).
    pub fn is_mountable(self) -> bool {
        matches!(self, Self::Healthy | Self::Unknown)
    }

    /// True when the socket is known-bad (stale or absent forwarding).
    pub fn is_broken(self) -> bool {
        matches!(self, Self::Stale | Self::Absent)
    }
}

/// Shell probe executed inside the VM. Prints exactly one of
/// `healthy` / `stale` / `absent` so the host side can classify the result
/// without depending on exit codes.
pub fn ssh_agent_socket_probe_script() -> String {
    format!(
        "src={FORWARDED_SSH_AGENT_SOCKET}; \
         if [ ! -e \"$src\" ] && [ ! -L \"$src\" ]; then echo absent; exit 0; fi; \
         tgt=$(readlink -f \"$src\" 2>/dev/null || true); \
         if [ -n \"$tgt\" ] && [ -S \"$tgt\" ]; then echo healthy; else echo stale; fi"
    )
}

/// Map the probe's stdout to a health verdict.
pub fn classify_ssh_agent_probe_output(stdout: &str) -> SshAgentSocketHealth {
    match stdout.trim() {
        "healthy" => SshAgentSocketHealth::Healthy,
        "stale" => SshAgentSocketHealth::Stale,
        "absent" => SshAgentSocketHealth::Absent,
        _ => SshAgentSocketHealth::Unknown,
    }
}

/// Outcome of repairing the forwarded SSH-agent symlink inside a running VM.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SshAgentSymlinkRepair {
    /// The forwarded path was a broken symlink, or absent, and now resolves to
    /// a live guest agent socket.
    Repaired {
        /// Path of the live guest agent socket that was linked.
        source: String,
    },
    /// The forwarded path already resolves to a live socket. Nothing was changed.
    AlreadyLive,
    /// The forwarded path exists and is not a symlink to a socket, or is a
    /// symlink to something other than a broken link. Barge never replaces it.
    Foreign,
    /// No live forwarded agent socket exists in the guest to link to.
    NoLiveAgent,
    /// The link was not made, or the output was not a recognised verdict.
    Failed,
}

/// A point where a concurrent writer could land between the repair's check and
/// its change. Production passes the shell no-op `:`. The race tests put a
/// competing socket there to prove the repair never displaces it.
#[derive(Debug, Clone, Copy)]
pub(super) struct RepairRaceHooks<'a> {
    /// Runs after every check, immediately before the one conditional `ln -s`.
    pub(super) before_link: &'a str,
}

pub(super) const NO_RACE_HOOKS: RepairRaceHooks<'static> = RepairRaceHooks { before_link: ":" };

/// Repair script run inside the VM. It prints exactly one verdict line.
///
/// It never moves or removes an existing entry. The only mutation is one
/// `ln -s` without `-f`, which creates a new name and fails if anything already
/// occupies it. The forwarded path itself is never touched:
///
/// - Absent path: the link is created at the forwarded path.
/// - Broken symlink to an absolute or relative target: the link is created at
///   that missing target, so the forwarded path resolves through a chain to the
///   live socket and its bytes stay as they were.
///
/// A live socket, a regular file, or a symlink to an existing non-socket is left
/// as it is. `privilege` prefixes the root-only commands: `sudo ` inside the VM,
/// empty for fixture runs.
fn ssh_agent_symlink_repair_script(
    forwarded: &str,
    candidates: &str,
    privilege: &str,
    hooks: RepairRaceHooks<'_>,
) -> String {
    let RepairRaceHooks { before_link } = hooks;
    format!(
        "src={forwarded}; \
         if [ -S \"$src\" ]; then echo live; exit 0; fi; \
         if [ -e \"$src\" ]; then echo foreign; exit 0; fi; \
         live=; for s in {candidates}; do if [ -S \"$s\" ]; then live=$s; break; fi; done; \
         if [ -z \"$live\" ]; then echo no-live-agent; exit 0; fi; \
         if [ -L \"$src\" ]; then \
           target=$(readlink \"$src\"); \
           case \"$target\" in /*) ;; *) target=\"$(dirname \"$src\")/$target\" ;; esac; \
           {privilege}mkdir -p \"$(dirname \"$target\")\" || exit 1; \
           {before_link}; \
           {privilege}ln -s \"$live\" \"$target\" && [ -S \"$src\" ] && echo \"repaired $live\" || echo failed; \
         else \
           {privilege}mkdir -p \"$(dirname \"$src\")\" || exit 1; \
           {before_link}; \
           {privilege}ln -s \"$live\" \"$src\" && [ -S \"$src\" ] && echo \"repaired $live\" || echo failed; \
         fi"
    )
}

/// Map the repair script's stdout to its verdict. Anything unrecognised is a
/// failed repair, never a success.
pub fn classify_ssh_agent_repair_output(stdout: &str) -> SshAgentSymlinkRepair {
    let line = stdout.trim();
    if let Some(source) = line.strip_prefix("repaired ") {
        return SshAgentSymlinkRepair::Repaired {
            source: source.to_owned(),
        };
    }
    match line {
        "live" => SshAgentSymlinkRepair::AlreadyLive,
        "foreign" => SshAgentSymlinkRepair::Foreign,
        "no-live-agent" => SshAgentSymlinkRepair::NoLiveAgent,
        _ => SshAgentSymlinkRepair::Failed,
    }
}

/// Guest repair inputs and its command deadline.
#[derive(Debug, Clone, Copy)]
pub(super) struct RepairRun<'a> {
    pub(super) forwarded: &'a str,
    pub(super) candidates: &'a str,
    pub(super) privilege: &'a str,
    pub(super) timeout: Duration,
    pub(super) hooks: RepairRaceHooks<'a>,
}

impl Colima {
    /// Probe the forwarded SSH-agent socket inside a running Colima VM, bounded
    /// by [`SSH_AGENT_PROBE_TIMEOUT`]. Any probe failure (or non-macOS host)
    /// resolves to [`SshAgentSocketHealth::Unknown`] so a flaky or unsupported
    /// check never blocks bring-up. macOS only.
    pub fn inspect_ssh_agent_socket(&self, profile: &str) -> SshAgentSocketHealth {
        self.inspect_ssh_agent_socket_with_deadline(
            profile,
            Some(Instant::now() + SSH_AGENT_PROBE_TIMEOUT),
        )
    }

    /// Deadline-aware probe of the forwarded SSH-agent socket. An expired
    /// deadline or non-macOS host never spawns and resolves to
    /// [`SshAgentSocketHealth::Unknown`]. macOS only.
    pub fn inspect_ssh_agent_socket_with_deadline(
        &self,
        profile: &str,
        deadline: Option<Instant>,
    ) -> SshAgentSocketHealth {
        self.inspect_ssh_agent_socket_for_os(self.host_os(), profile, deadline)
    }

    pub(super) fn inspect_ssh_agent_socket_for_os(
        &self,
        host_os: &str,
        profile: &str,
        deadline: Option<Instant>,
    ) -> SshAgentSocketHealth {
        if require_macos_host(host_os, "colima SSH-agent socket probe").is_err() {
            return SshAgentSocketHealth::Unknown;
        }
        let timeout = match deadline {
            Some(limit) => {
                let remaining = limit.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return SshAgentSocketHealth::Unknown;
                }
                remaining
            }
            None => SSH_AGENT_PROBE_TIMEOUT,
        };
        let probe = ssh_agent_socket_probe_script();
        let mut command = self.colima_command();
        command.args([
            "ssh",
            "--profile",
            profile,
            "--",
            "sh",
            "-c",
            probe.as_str(),
        ]);
        match Invocation::new(command, "colima SSH-agent socket probe", timeout).output() {
            Ok(output) if output.status.success() => {
                classify_ssh_agent_probe_output(&String::from_utf8_lossy(&output.stdout))
            }
            _ => SshAgentSocketHealth::Unknown,
        }
    }

    /// Repair the forwarded SSH-agent symlink inside a running Colima VM
    /// without stopping or restarting it. Runs through `colima ssh`, bounded by
    /// [`SSH_AGENT_REPAIR_TIMEOUT`]. macOS only.
    ///
    /// # Errors
    /// Returns a typed error when the command fails, times out, or is
    /// unavailable on this platform.
    pub fn repair_ssh_agent_symlink(
        &self,
        profile: &str,
    ) -> Result<SshAgentSymlinkRepair, ColimaError> {
        self.repair_ssh_agent_symlink_for_os(self.host_os(), profile)
    }

    pub(super) fn repair_ssh_agent_symlink_for_os(
        &self,
        host_os: &str,
        profile: &str,
    ) -> Result<SshAgentSymlinkRepair, ColimaError> {
        require_macos_host(host_os, "colima SSH-agent symlink repair")?;
        validate_profile_name(profile)?;
        repair_colima_ssh_agent_symlink_with(
            profile,
            self.colima_command(),
            RepairRun {
                forwarded: FORWARDED_SSH_AGENT_SOCKET,
                candidates: GUEST_FORWARDED_AGENT_GLOB,
                privilege: "sudo -n ",
                timeout: SSH_AGENT_REPAIR_TIMEOUT,
                hooks: NO_RACE_HOOKS,
            },
        )
    }
}

pub(super) fn repair_colima_ssh_agent_symlink_with(
    profile: &str,
    mut command: Command,
    run: RepairRun<'_>,
) -> Result<SshAgentSymlinkRepair, ColimaError> {
    let script =
        ssh_agent_symlink_repair_script(run.forwarded, run.candidates, run.privilege, run.hooks);
    command.args([
        "ssh",
        "--profile",
        profile,
        "--",
        "sh",
        "-c",
        script.as_str(),
    ]);
    let output = run_capture(command, "colima SSH-agent symlink repair", run.timeout)?;
    Ok(classify_ssh_agent_repair_output(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Whether one rendered compose document mounts the forwarded host SSH-agent
/// socket on `service`. Returns `None` when the document does not define
/// `service` or is not valid YAML.
pub fn compose_service_mounts_host_ssh_agent(content: &str, service: &str) -> Option<bool> {
    let document: serde_yaml::Value = serde_yaml::from_str(content).ok()?;
    let definition = document.get("services")?.get(service)?;
    let Some(volumes) = definition
        .get("volumes")
        .and_then(|value| value.as_sequence())
    else {
        return Some(false);
    };
    Some(volumes.iter().any(|volume| {
        match volume {
            serde_yaml::Value::String(text) => text
                .split(':')
                .any(|part| part == FORWARDED_SSH_AGENT_SOCKET),
            serde_yaml::Value::Mapping(_) => {
                volume.get("target").and_then(|value| value.as_str())
                    == Some(FORWARDED_SSH_AGENT_SOCKET)
            }
            _ => false,
        }
    }))
}

/// What a bring-up does with the forwarded SSH-agent socket.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SshAgentSocketOutcome {
    /// Bring-up continues. `relinked` names the live socket when Barge
    /// repaired the link.
    Proceed {
        /// Path of the live guest socket if repaired in place.
        relinked: Option<String>,
    },
    /// Bring-up stops. The workspace mounts the host agent, which cannot be
    /// used, so its containers would be stranded in `Created`.
    Refuse(String),
}

/// Decide a bring-up's outcome for the host SSH-agent socket.
///
/// Workloads that do not mount the agent never probe or repair the shared VM,
/// so their bring-up is unaffected. For a mounting workload, a broken socket is
/// repaired when a live guest agent exists, and otherwise refuses. The probe
/// and the repair run lazily, so they only happen when they are needed.
pub fn ssh_agent_bring_up_decision(
    profile: &str,
    mounts_agent: bool,
    probe: impl FnOnce() -> SshAgentSocketHealth,
    repair: impl FnOnce() -> Result<SshAgentSymlinkRepair, ColimaError>,
    advice_mode: ColimaAdviceMode,
) -> SshAgentSocketOutcome {
    ssh_agent_bring_up_decision_for("Barge", profile, mounts_agent, probe, repair, advice_mode)
}

impl Colima {
    /// Choose SSH-agent bring-up behavior using this handle's caller name.
    pub fn ssh_agent_bring_up_decision(
        &self,
        profile: &str,
        mounts_agent: bool,
        probe: impl FnOnce() -> SshAgentSocketHealth,
        repair: impl FnOnce() -> Result<SshAgentSymlinkRepair, ColimaError>,
        advice_mode: ColimaAdviceMode,
    ) -> SshAgentSocketOutcome {
        ssh_agent_bring_up_decision_for(
            self.caller_name(),
            profile,
            mounts_agent,
            probe,
            repair,
            advice_mode,
        )
    }
}

/// Choose SSH-agent bring-up behavior, naming the calling tool in advice.
pub fn ssh_agent_bring_up_decision_for(
    caller: &str,
    profile: &str,
    mounts_agent: bool,
    probe: impl FnOnce() -> SshAgentSocketHealth,
    repair: impl FnOnce() -> Result<SshAgentSymlinkRepair, ColimaError>,
    advice_mode: ColimaAdviceMode,
) -> SshAgentSocketOutcome {
    let caller = if caller.trim().is_empty() {
        "Barge"
    } else {
        caller.trim()
    };
    if !mounts_agent {
        return SshAgentSocketOutcome::Proceed { relinked: None };
    }
    let health = probe();
    if !health.is_broken() {
        return SshAgentSocketOutcome::Proceed { relinked: None };
    }
    match repair() {
        Ok(SshAgentSymlinkRepair::Repaired { source }) => {
            return SshAgentSocketOutcome::Proceed {
                relinked: Some(source),
            };
        }
        Ok(SshAgentSymlinkRepair::AlreadyLive) => {
            return SshAgentSocketOutcome::Proceed { relinked: None };
        }
        _ => {}
    }
    let detail = match health {
        SshAgentSocketHealth::Stale => "is stale (the host SSH-agent socket rotated)",
        _ => "is not set up",
    };
    let fix = match advice_mode {
        ColimaAdviceMode::Interactive => {
            format!("Fix: run `colima restart {profile}`, then re-run this command.")
        }
        ColimaAdviceMode::Automated => {
            colima_profile_recovery_advice(profile, ColimaAdviceMode::Automated)
        }
    };
    SshAgentSocketOutcome::Refuse(format!(
        "workspace SSH-agent forwarding {detail} on Colima profile `{profile}`. The workspace \
         mounts the host agent at {FORWARDED_SSH_AGENT_SOCKET}, and its container cannot start without \
         a live socket there. {caller} did not start the workspace: no live guest agent socket \
         could be linked. {fix}"
    ))
}
