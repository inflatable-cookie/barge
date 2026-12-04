//! Platform requests, placement and execution evidence. The initiator
//! executes a local resolution and records its result.

mod capacity;
mod cwd;
mod display;
mod machine_state;
mod machines;
mod outputs;
mod placement;
mod platform;
mod targets;
mod wait;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::container::{
    ContainerClass, ContainerLease, ContainerLeaseOutcome, ContainerLeaseRequest,
};
use crate::{os, root, Barge, Result};

use self::machine_state::Unavailable;
use self::targets::Targets;
use self::wait::{Queue, Waiter};

pub use crate::container::ContainerOwner as RunOwner;
pub use capacity::{HostCapacity, HostReservation};
pub use cwd::{resolve_cwd, validate_cwd, MAX_CWD_BYTES};
pub use display::{DefaultDisplay, DisplayLease, DisplayLock, DisplayUnavailable, LockState};
pub use machines::{
    MachineEndReason, MachineHold, MachineLease, MachineLeaseStatus, MachineStatus,
};
pub use outputs::{
    missing_outputs, validate_output_path, validate_outputs, OutputRecord, OutputSpec, OutputStatus,
};
pub use placement::{
    CandidateNote, CandidateStatus, NoRemoteStateProbe, RemoteLiveState, RemoteLoad,
    RemoteStateProbe, UserActivitySource,
};
pub use platform::{validate_image_profile, PlatformConstraint, PlatformRequirement};
pub use targets::{
    read_git_relay_policy, GitRelayPolicy, LocalContainerTargetView, RemoteRunTargetView,
    RunTargetCapabilitiesView, RunTargetsView, SkippedRemoteTargetView, WhenUserActive,
};

/// Execution phase of a version 2 remote run, used to scope secrets and Git
/// credential relay access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    /// The pre-command preparation phase (`RunRequest.prepare`).
    Prepare,
    /// The main command phase (`RunRequest.command`).
    Command,
    /// A phase introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

impl RunPhase {
    /// Stable snake_case name used in config, wire documents and audit logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::Command => "command",
            Self::Unknown => "unknown",
        }
    }
}

/// Submodule materialisation policy for a version 2 remote run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmoduleMode {
    /// Materialise gitlinked submodules at their recorded commits before prepare.
    Checkout,
}

/// Remote execution semantics selected by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub enum RunVersion {
    /// Legacy Rust and Cargo integration.
    #[default]
    V1 = 1,
    /// Generic places and phases.
    V2 = 2,
}

impl RunVersion {
    /// Omit version 1 when writing a request for compatibility with older daemons.
    pub fn is_legacy(&self) -> bool {
        *self == Self::V1
    }

    /// Validate the phase options before sending or accepting a remote run.
    pub fn validate_phases(self, prepare: Option<&[String]>, command_offline: bool) -> Result<()> {
        if self.is_legacy() && (prepare.is_some() || command_offline) {
            return Err(crate::Error::usage(
                "prepare and command_offline require run version 2",
            ));
        }
        if prepare.is_some_and(|argv| argv.first().is_none_or(|arg| arg.trim().is_empty())) {
            return Err(crate::Error::usage("prepare argv must not be empty"));
        }
        Ok(())
    }

    /// Validate submodule options before sending or accepting a remote run.
    pub fn validate_submodules(self, submodules: Option<SubmoduleMode>) -> Result<()> {
        if self.is_legacy() && submodules.is_some() {
            return Err(crate::Error::usage("submodules require run version 2"));
        }
        Ok(())
    }
}

impl TryFrom<u32> for RunVersion {
    type Error = crate::Error;

    fn try_from(version: u32) -> Result<Self> {
        match version {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            _ => Err(crate::Error::usage(format!(
                "unsupported run version {version}"
            ))),
        }
    }
}

impl From<RunVersion> for u32 {
    fn from(version: RunVersion) -> Self {
        version as Self
    }
}

/// A request for a platform and its minimum capabilities.
///
/// Its `platform` may be a platform string with need suffixes, such as
/// `any+display`. Those needs merge into the request when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RunRequestWire")]
pub struct RunRequest {
    /// Omitted means `local`.
    #[serde(default)]
    pub platform: PlatformConstraint,
    #[serde(default)]
    pub needs: Capabilities,
    /// Operator-allowlisted image profile required on the remote daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub source: RunSource,
    /// Omitted means legacy execution (version 1).
    #[serde(default, skip_serializing_if = "RunVersion::is_legacy")]
    pub version: RunVersion,
    /// Version 2 only. Remote argv to run before the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<Vec<String>>,
    pub command: Vec<String>,
    /// Working directory inside the checkout, relative with `/` separators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Version 2 only. Disable networking for the remote command in Podman.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command_offline: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Client-side version 2 environment defaults, merged remotely only when
    /// the connected daemon advertises `env_places` and never over `env`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_place_defaults: BTreeMap<String, String>,
    pub budget: Duration,
    pub fallback: Fallback,
    /// Project name to adopt for a local container placement.
    #[serde(default)]
    pub container_project: Option<String>,
    pub owner: RunOwner,
    /// Files to collect from a remote run's work tree after the command ends,
    /// whatever its outcome. Local placements run in the caller's own tree and
    /// ignore this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputSpec>,
    /// The cap on all collected output bytes together. Required with `outputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs_max_bytes: Option<u64>,
    /// Named secrets to resolve on the initiator and deliver sealed to a remote run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Version 2 only. Submodule materialisation policy for remote runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodules: Option<SubmoduleMode>,
}

impl RunRequest {
    /// Replace the platform with one read from a platform string, and merge
    /// its needs into the request's own needs. A named image in the platform
    /// string replaces the request's image.
    pub fn set_platform(&mut self, requirement: PlatformRequirement) {
        self.platform = requirement.platform;
        self.needs.merge(&requirement.needs);
        if requirement.image.is_some() {
            self.image = requirement.image;
        }
        if requirement.remote {
            self.fallback = Fallback::RemoteOnly;
        }
    }

    /// Validate the optional image profile and its use with the platform.
    pub fn validate_image(&self) -> Result<()> {
        if let Some(image) = &self.image {
            validate_image_profile(image)?;
            if self.platform == PlatformConstraint::Local {
                return Err(crate::Error::usage(format!(
                    "image profile {image:?} requires a remote platform"
                )));
            }
        }
        Ok(())
    }

    /// Set or clear the checkout-relative working directory after validating
    /// and normalising `.` and empty values to `None`.
    pub fn set_cwd(&mut self, cwd: Option<&str>) -> Result<()> {
        self.cwd = validate_cwd(cwd)?;
        Ok(())
    }
}

/// The request as it arrives on the wire. Its `platform` may carry need
/// suffixes, which merge into `needs` in the conversion to [`RunRequest`].
#[derive(Deserialize)]
struct RunRequestWire {
    #[serde(default)]
    platform: PlatformRequirement,
    #[serde(default)]
    needs: Capabilities,
    #[serde(default)]
    image: Option<String>,
    source: RunSource,
    #[serde(default)]
    version: RunVersion,
    #[serde(default)]
    prepare: Option<Vec<String>>,
    command: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    command_offline: bool,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    env_place_defaults: BTreeMap<String, String>,
    budget: Duration,
    fallback: Fallback,
    #[serde(default)]
    container_project: Option<String>,
    owner: RunOwner,
    #[serde(default)]
    outputs: Vec<OutputSpec>,
    #[serde(default)]
    outputs_max_bytes: Option<u64>,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    submodules: Option<SubmoduleMode>,
}

impl From<RunRequestWire> for RunRequest {
    fn from(wire: RunRequestWire) -> Self {
        let mut needs = wire.needs;
        needs.merge(&wire.platform.needs);
        Self {
            platform: wire.platform.platform,
            needs,
            image: wire.platform.image.or(wire.image),
            source: wire.source,
            version: wire.version,
            prepare: wire.prepare,
            command: wire.command,
            cwd: wire.cwd.filter(|value| !value.is_empty() && value != "."),
            command_offline: wire.command_offline,
            env: wire.env,
            env_place_defaults: wire.env_place_defaults,
            budget: wire.budget,
            fallback: if wire.platform.remote {
                Fallback::RemoteOnly
            } else {
                wire.fallback
            },
            container_project: wire.container_project,
            owner: wire.owner,
            outputs: wire.outputs,
            outputs_max_bytes: wire.outputs_max_bytes,
            secrets: wire.secrets,
            submodules: wire.submodules,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    pub os: String,
    pub arch: String,
}

/// The account environment configured by the remote machine's operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    Managed,
    Workstation,
    /// A mode introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

/// Lower bounds on a target's resources. Start with `Default::default()`
/// and set the fields the run needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    pub min_cores: Option<u32>,
    pub min_memory_bytes: Option<u64>,
    pub gpu: bool,
    pub display: bool,
    pub min_vram_bytes: Option<u64>,
    /// Exact labels that the remote daemon must report.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

impl Capabilities {
    /// Fold another request's needs into these, keeping the stricter value:
    /// flags are ORed, minimums take the larger value and labels form a union.
    pub fn merge(&mut self, other: &Self) {
        self.display |= other.display;
        self.gpu |= other.gpu;
        self.min_cores = self.min_cores.max(other.min_cores);
        self.min_memory_bytes = self.min_memory_bytes.max(other.min_memory_bytes);
        self.min_vram_bytes = self.min_vram_bytes.max(other.min_vram_bytes);
        for label in &other.labels {
            if !self.labels.contains(label) {
                self.labels.push(label.clone());
            }
        }
    }

    fn met_by_host(&self, gpu: bool, vram_gib: u64) -> bool {
        self.labels.is_empty()
            && (!self.needs_gpu() || gpu)
            && self.min_vram_bytes.unwrap_or_default()
                <= vram_gib.saturating_mul(1024 * 1024 * 1024)
            && self.min_cores.is_none_or(|min| {
                min == 0
                    || std::thread::available_parallelism()
                        .is_ok_and(|cores| cores.get() as u64 >= u64::from(min))
            })
            && self
                .min_memory_bytes
                .is_none_or(|min| min == 0 || os::memory_bytes().is_some_and(|bytes| bytes >= min))
    }

    fn needs_gpu(&self) -> bool {
        self.gpu || self.min_vram_bytes.unwrap_or_default() > 0
    }
}

/// How a remote run's source tree was delivered to the remote machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSourceMode {
    /// Synchronized via the bare mirror and a Git bundle.
    Bundle,
    /// Seeded the bare mirror with a shallow Git pack.
    Seed,
    /// Uploaded and unpacked as a tree archive without `.git` (shallow checkout fallback).
    Archive,
    /// A source mode introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSource {
    pub repo: String,
    pub base: String,
    pub tree: String,
    /// Initiator-local path to a Git bundle.
    pub bundle: Option<PathBuf>,
    /// Initiator-local path to a tar archive of the base tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<PathBuf>,
    /// Initiator-local path to a binary patch.
    pub patch: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    LocalAllowed,
    RemoteOnly,
    LocalOnly,
}

/// The result of an attempted resolution. A container or machine lease
/// reserves a slot. The initiator returns it once the work has stopped.
#[derive(Debug)]
#[must_use]
#[non_exhaustive]
pub enum Resolution {
    LocalNative {
        why: String,
        candidates: Vec<CandidateNote>,
        /// The host reservation from the caller's [`HostCapacity`], when one
        /// gated this placement. `None` means the host was taken without one
        /// (no capacity supplied, `local_only`, `local`, or the wait expired
        /// and the host became the floor). The caller then admits the run
        /// through its own queue, as before.
        reservation: Option<Box<dyn HostReservation>>,
    },
    LocalDisplay {
        lease: DisplayLease,
        why: String,
        candidates: Vec<CandidateNote>,
    },
    LocalContainer {
        lease: ContainerLease,
        why: String,
        candidates: Vec<CandidateNote>,
    },
    Remote {
        lease: MachineLease,
        why: String,
        candidates: Vec<CandidateNote>,
    },
    Denied {
        reason: DenyReason,
        why: String,
        candidates: Vec<CandidateNote>,
    },
}

impl Resolution {
    /// Short human-readable explanation of why this placement was chosen or denied.
    pub fn why(&self) -> &str {
        match self {
            Self::LocalNative { why, .. }
            | Self::LocalDisplay { why, .. }
            | Self::LocalContainer { why, .. }
            | Self::Remote { why, .. }
            | Self::Denied { why, .. } => why,
        }
    }

    /// Per-candidate notes recorded during placement.
    pub fn candidates(&self) -> &[CandidateNote] {
        match self {
            Self::LocalNative { candidates, .. }
            | Self::LocalDisplay { candidates, .. }
            | Self::LocalContainer { candidates, .. }
            | Self::Remote { candidates, .. }
            | Self::Denied { candidates, .. } => candidates,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DenyReason {
    NoDisplayAvailable {
        detail: DisplayUnavailable,
    },
    NoMatchingPlatform,
    UnmetCapability,
    FallbackForbidden,
    MachinesFull,
    MachinesHeld,
    MachinesFiltered {
        detail: String,
    },
    ProfileFull {
        profile: String,
        max: u32,
        active: u32,
    },
}

/// Read-only placement preview. A named machine or profile carries no
/// reservation or guarantee of worker capacity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunPreview {
    LocalNative {
        why: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<CandidateNote>,
    },
    LocalDisplay {
        why: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<CandidateNote>,
    },
    LocalContainer {
        profile: String,
        why: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<CandidateNote>,
    },
    Remote {
        machine: String,
        why: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<CandidateNote>,
    },
    Denied {
        reason: DenyReason,
        why: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        candidates: Vec<CandidateNote>,
    },
}

impl RunPreview {
    /// Short human-readable explanation of why this placement was chosen or denied.
    pub fn why(&self) -> &str {
        match self {
            Self::LocalNative { why, .. }
            | Self::LocalDisplay { why, .. }
            | Self::LocalContainer { why, .. }
            | Self::Remote { why, .. }
            | Self::Denied { why, .. } => why,
        }
    }

    /// Per-candidate notes recorded during placement.
    pub fn candidates(&self) -> &[CandidateNote] {
        match self {
            Self::LocalNative { candidates, .. }
            | Self::LocalDisplay { candidates, .. }
            | Self::LocalContainer { candidates, .. }
            | Self::Remote { candidates, .. }
            | Self::Denied { candidates, .. } => candidates,
        }
    }
}

enum FallbackPlacement {
    Native,
    Container(String),
    Denied(DenyReason),
}

/// Advisory position among this process's waiting runs for a machine or
/// profile, starting at one. Other processes compete independently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub machine_or_profile: String,
    pub position: u32,
}

/// Evidence of a run, constructible by the initiator for local execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    pub machine: String,
    pub platform: Platform,
    pub repo: String,
    pub base: String,
    pub patch_digest: Option<String>,
    pub tree: String,
    pub toolchain: Option<String>,
    pub command: Vec<String>,
    /// Working directory inside the checkout, when set on the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub started_ms: u64,
    pub finished_ms: u64,
    pub waking_ms: Option<u64>,
    pub outcome: RunOutcome,
    /// The prepare phase ended the run before the command started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_stage: Option<RunStage>,
    pub log: LogRef,
    pub area: Option<AreaUse>,
    /// One record per declared output, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputRecord>,
    /// How a remote run's source tree was synced (`bundle` or `archive`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mode: Option<RunSourceMode>,
    /// Local podman image reference used for a remote run, when configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Operator-selected mode of the daemon that executed the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<RunMode>,
    /// Labels configured on the daemon that executed the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunOutcome {
    Exited {
        code: i32,
    },
    Signalled {
        signal: i32,
    },
    Infrastructure {
        stage: RunStage,
        reason: String,
    },
    Cancelled,
    BudgetExpired,
    /// An outcome introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStage {
    Connecting,
    Waking,
    Syncing,
    Toolchain,
    Fetching,
    Preparing,
    Running,
    /// A stage introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRef {
    pub digest: String,
    pub location: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AreaUse {
    pub id: String,
    pub bytes: u64,
}

/// The request as the host display alone would see it.
fn host_only(request: &RunRequest) -> RunRequest {
    RunRequest {
        fallback: Fallback::LocalOnly,
        ..request.clone()
    }
}

impl Barge {
    /// Read the account's validated run targets without changing account state.
    ///
    /// Returns `Ok(None)` only when `run-targets.json` is absent. A present file
    /// with no targets returns an empty [`RunTargetsView`].
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or contains malformed known fields.
    pub fn run_targets(&self) -> Result<Option<RunTargetsView>> {
        Targets::read_if_present(self.state_dir())?
            .map(|targets| targets.view(self.state_dir()))
            .transpose()
    }

    /// Resolve a run and hold a worker lease for a remote machine or local
    /// container. `None` returns immediately when full.
    ///
    /// Performs no network I/O (places remotes by slots alone). Callers that
    /// manage remote `barged` machines should use [`Self::run_resolve_with_probe`]
    /// or `barge_machine::run_resolve` to enable live-state filtering and ranking.
    pub fn run_resolve(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
    ) -> Result<Resolution> {
        self.run_resolve_with_probe(request, wait, progress, &NoRemoteStateProbe)
    }

    /// Resolve a run using an injected remote live-state probe.
    pub fn run_resolve_with_probe(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        probe: &dyn RemoteStateProbe,
    ) -> Result<Resolution> {
        self.run_resolve_with(request, wait, progress, &DefaultDisplay, probe)
    }

    /// Resolve using an injected console probe.
    pub fn run_resolve_with_display(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
    ) -> Result<Resolution> {
        self.run_resolve_with(request, wait, progress, lock, &NoRemoteStateProbe)
    }

    /// Resolve using injected console and remote live-state probes.
    pub fn run_resolve_with(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
    ) -> Result<Resolution> {
        self.resolve_placement(request, wait, progress, lock, probe, None)
    }

    /// Resolve with the caller's host capacity gating a host placement.
    ///
    /// A `local_allowed` run that matches the host takes a free remote slot
    /// first. Otherwise the host needs a reservation from `capacity`, and the
    /// run waits on remote slots and host reservations together until one
    /// qualifies, or until `wait` expires, when the host runs it without a
    /// reservation. `local_only`, `local` and display runs keep their existing
    /// rules and never wait on `capacity`. With `None` this behaves as
    /// [`Self::run_resolve_with_probe`].
    pub fn run_resolve_with_capacity(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        probe: &dyn RemoteStateProbe,
        capacity: Option<&dyn HostCapacity>,
    ) -> Result<Resolution> {
        self.resolve_placement(request, wait, progress, &DefaultDisplay, probe, capacity)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_placement(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
        capacity: Option<&dyn HostCapacity>,
    ) -> Result<Resolution> {
        let _ = validate_cwd(request.cwd.as_deref())?;
        request.version.validate_submodules(request.submodules)?;
        request.validate_image()?;
        if request.platform == PlatformConstraint::Local {
            return self.resolve_local(request, wait, progress, lock);
        }
        let mut targets = Targets::read(self.state_dir())?;
        if request.needs.display {
            return self.resolve_display(request, targets, wait, progress, lock, probe);
        }
        if let Some(capacity) = capacity.filter(|_| self.host_matches_local(request, &targets)) {
            return self.resolve_host_or_remote(
                request,
                &mut targets,
                wait,
                progress,
                probe,
                capacity,
            );
        }
        let host_matches = self.host_matches_local(request, &targets);
        let (unavailable, mut candidates, waited) = if request.fallback == Fallback::LocalOnly {
            (Unavailable::NoMatch, Vec::new(), Duration::ZERO)
        } else {
            let host_load = self.core.os.host_load();
            let host_critical = host_load.is_critical();
            // A host that matches, meets the needs and is not under critical
            // memory pressure runs the work now rather than wait for a busy
            // machine. When host pressure is critical, wait up to `wait` so a
            // remote or host pressure relief can take the run first.
            let remote_wait = if host_matches && !host_critical {
                Duration::ZERO
            } else {
                wait.unwrap_or_default()
            };
            let (remote, waited) = self.resolve_remote(
                request,
                &mut targets,
                remote_wait,
                progress,
                probe,
                host_matches && host_critical,
            )?;
            let mut candidates = remote.candidates;
            match remote.lease {
                Ok((lease, why)) => {
                    if host_matches {
                        candidates.push(CandidateNote {
                            target: "host".to_owned(),
                            status: CandidateStatus::Eligible,
                            note: placement::host_summary(&host_load),
                        });
                    }
                    return Ok(Resolution::Remote {
                        lease,
                        why,
                        candidates,
                    });
                }
                Err(unavailable) => (unavailable, candidates, waited),
            }
        };
        let profile =
            match self.fallback_placement(request, &targets, unavailable, &mut candidates)? {
                FallbackPlacement::Native => {
                    // Only `local_allowed` waits on host critical memory pressure;
                    // `local_only` preserves immediate resolution semantics.
                    let host_load = match wait {
                        Some(limit) if request.fallback == Fallback::LocalAllowed => {
                            self.wait_for_host_pressure_clear(limit.saturating_sub(waited))
                        }
                        _ => self.core.os.host_load(),
                    };
                    candidates.push(CandidateNote {
                        target: "host".to_owned(),
                        status: CandidateStatus::Selected,
                        note: placement::host_summary(&host_load),
                    });
                    let why = placement::explain_host(&candidates, &host_load);
                    return Ok(Resolution::LocalNative {
                        why,
                        candidates,
                        reservation: None,
                    });
                }
                FallbackPlacement::Denied(reason) => {
                    let why = placement::explain_denied(&reason, &candidates);
                    return Ok(Resolution::Denied {
                        reason,
                        why,
                        candidates,
                    });
                }
                FallbackPlacement::Container(profile) => profile,
            };
        let lease_request = ContainerLeaseRequest {
            profile,
            project: match &request.container_project {
                Some(project) => project.clone(),
                None => format!("run-{}", root::mint_id()?),
            },
            owner: request.owner.clone(),
            class: ContainerClass::Worker,
            hold: true,
            wait: wait.map(|wait| wait.saturating_sub(waited)),
        };
        let mut waiter = None;
        let outcome = self.container_lease_with_progress(&lease_request, &mut || {
            Waiter::report(
                &mut waiter,
                self.state_dir(),
                Queue::Profile,
                &lease_request.profile,
                progress,
            );
        })?;
        Ok(match outcome {
            ContainerLeaseOutcome::Leased(lease) => {
                candidates.push(CandidateNote {
                    target: lease.profile().to_owned(),
                    status: CandidateStatus::Selected,
                    note: "local container".to_owned(),
                });
                let why = placement::explain_container(lease.profile(), &candidates);
                Resolution::LocalContainer {
                    lease,
                    why,
                    candidates,
                }
            }
            ContainerLeaseOutcome::Full {
                profile,
                max,
                active,
            } => {
                let reason = DenyReason::ProfileFull {
                    profile,
                    max,
                    active,
                };
                let why = placement::explain_denied(&reason, &candidates);
                Resolution::Denied {
                    reason,
                    why,
                    candidates,
                }
            }
            ContainerLeaseOutcome::NotManaged => {
                let reason = DenyReason::NoMatchingPlatform;
                let why = placement::explain_denied(&reason, &candidates);
                Resolution::Denied {
                    reason,
                    why,
                    candidates,
                }
            }
        })
    }

    /// Preview placement without taking a lease or opening the source files.
    ///
    /// Performs no network I/O (places remotes by slots alone). Callers that
    /// manage remote `barged` machines should use [`Self::run_preview_with_probe`]
    /// or `barge_machine::run_preview` to include live remote state.
    pub fn run_preview(&self, request: &RunRequest) -> Result<RunPreview> {
        self.run_preview_with_probe(request, &NoRemoteStateProbe)
    }

    /// Preview placement using an injected remote live-state probe.
    pub fn run_preview_with_probe(
        &self,
        request: &RunRequest,
        probe: &dyn RemoteStateProbe,
    ) -> Result<RunPreview> {
        self.run_preview_with(request, &DefaultDisplay, probe)
    }

    /// Preview using an injected console probe.
    pub fn run_preview_with_display(
        &self,
        request: &RunRequest,
        lock: &dyn DisplayLock,
    ) -> Result<RunPreview> {
        self.run_preview_with(request, lock, &NoRemoteStateProbe)
    }

    /// Preview using injected console and remote live-state probes.
    pub fn run_preview_with(
        &self,
        request: &RunRequest,
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
    ) -> Result<RunPreview> {
        let _ = validate_cwd(request.cwd.as_deref())?;
        request.version.validate_submodules(request.submodules)?;
        request.validate_image()?;
        if request.platform == PlatformConstraint::Local {
            return self.preview_local(request, lock);
        }
        let targets = Targets::read(self.state_dir())?;
        if request.needs.display {
            return self.preview_display(request, &targets, lock, probe);
        }
        let host_matches = self.host_matches_local(request, &targets);
        let host_load = self.core.os.host_load();
        let (unavailable, mut candidates) = if request.fallback == Fallback::LocalOnly {
            (Unavailable::NoMatch, Vec::new())
        } else {
            let remote = self.preview_remote(request, &targets, probe)?;
            let mut candidates = remote.candidates;
            match remote.machine {
                Ok((machine, why)) => {
                    if host_matches {
                        candidates.push(CandidateNote {
                            target: "host".to_owned(),
                            status: CandidateStatus::Eligible,
                            note: placement::host_summary(&host_load),
                        });
                    }
                    return Ok(RunPreview::Remote {
                        machine: machine.to_owned(),
                        why,
                        candidates,
                    });
                }
                Err(unavailable) => (unavailable, candidates),
            }
        };
        Ok(
            match self.fallback_placement(request, &targets, unavailable, &mut candidates)? {
                FallbackPlacement::Native => {
                    candidates.push(CandidateNote {
                        target: "host".to_owned(),
                        status: CandidateStatus::Selected,
                        note: placement::host_summary(&host_load),
                    });
                    let why = placement::explain_host(&candidates, &host_load);
                    RunPreview::LocalNative { why, candidates }
                }
                FallbackPlacement::Denied(reason) => {
                    let why = placement::explain_denied(&reason, &candidates);
                    RunPreview::Denied {
                        reason,
                        why,
                        candidates,
                    }
                }
                FallbackPlacement::Container(profile) => {
                    candidates.push(CandidateNote {
                        target: profile.clone(),
                        status: CandidateStatus::Selected,
                        note: "local container".to_owned(),
                    });
                    let why = placement::explain_container(&profile, &candidates);
                    RunPreview::LocalContainer {
                        profile,
                        why,
                        candidates,
                    }
                }
            },
        )
    }

    /// `local` runs on this machine. Without a display need it takes no lease;
    /// it reads targets only when GPU capabilities are required. With a display
    /// need, it considers only the host display, as `Fallback::LocalOnly` does.
    /// Unlike `LocalOnly`, it never uses a container.
    fn resolve_local(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
    ) -> Result<Resolution> {
        if request.fallback == Fallback::RemoteOnly {
            let reason = DenyReason::FallbackForbidden;
            let why = placement::explain_denied(&reason, &[]);
            return Ok(Resolution::Denied {
                reason,
                why,
                candidates: Vec::new(),
            });
        }
        if request.needs.display {
            let targets = Targets::read(self.state_dir())?;
            return self.resolve_display(
                &host_only(request),
                targets,
                wait,
                progress,
                lock,
                &NoRemoteStateProbe,
            );
        }
        Ok(if self.local_host_meets(request)? {
            let host_load = self.core.os.host_load();
            let candidates = vec![CandidateNote {
                target: "host".to_owned(),
                status: CandidateStatus::Selected,
                note: placement::host_summary(&host_load),
            }];
            let why = placement::explain_host(&candidates, &host_load);
            Resolution::LocalNative {
                why,
                candidates,
                reservation: None,
            }
        } else {
            let reason = DenyReason::UnmetCapability;
            let why = placement::explain_denied(&reason, &[]);
            Resolution::Denied {
                reason,
                why,
                candidates: Vec::new(),
            }
        })
    }

    fn local_host_meets(&self, request: &RunRequest) -> Result<bool> {
        if request.needs.needs_gpu() {
            Ok(Targets::read(self.state_dir())?.host_meets(&request.needs))
        } else {
            Ok(request.needs.met_by_host(false, 0))
        }
    }

    fn preview_local(&self, request: &RunRequest, lock: &dyn DisplayLock) -> Result<RunPreview> {
        if request.fallback == Fallback::RemoteOnly {
            let reason = DenyReason::FallbackForbidden;
            let why = placement::explain_denied(&reason, &[]);
            return Ok(RunPreview::Denied {
                reason,
                why,
                candidates: Vec::new(),
            });
        }
        if request.needs.display {
            let targets = Targets::read(self.state_dir())?;
            return self.preview_display(&host_only(request), &targets, lock, &NoRemoteStateProbe);
        }
        Ok(if self.local_host_meets(request)? {
            let host_load = self.core.os.host_load();
            let candidates = vec![CandidateNote {
                target: "host".to_owned(),
                status: CandidateStatus::Selected,
                note: placement::host_summary(&host_load),
            }];
            let why = placement::explain_host(&candidates, &host_load);
            RunPreview::LocalNative { why, candidates }
        } else {
            let reason = DenyReason::UnmetCapability;
            let why = placement::explain_denied(&reason, &[]);
            RunPreview::Denied {
                reason,
                why,
                candidates: Vec::new(),
            }
        })
    }

    /// Poll host load until critical memory pressure clears or `limit` elapses.
    fn wait_for_host_pressure_clear(&self, limit: Duration) -> os::HostLoad {
        const POLL: Duration = Duration::from_millis(20);
        let started = Instant::now();
        let mut load = self.core.os.host_load();
        while load.is_critical() {
            let remaining = limit.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(POLL.min(remaining));
            load = self.core.os.host_load();
        }
        load
    }

    /// Whether the host matches a `local_allowed` request's platform and capabilities.
    fn host_matches_local(&self, request: &RunRequest, targets: &Targets) -> bool {
        request.fallback == Fallback::LocalAllowed
            && request.image.is_none()
            && request
                .platform
                .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH))
            && targets.host_meets(&request.needs)
    }

    fn fallback_placement(
        &self,
        request: &RunRequest,
        targets: &Targets,
        unavailable: Unavailable,
        candidates: &mut Vec<CandidateNote>,
    ) -> Result<FallbackPlacement> {
        let remote_denial = if request.fallback == Fallback::LocalOnly {
            None
        } else {
            unavailable.denial().or_else(|| {
                targets
                    .remote_platform_matches(request)
                    .then_some(DenyReason::UnmetCapability)
            })
        };
        if request.fallback == Fallback::RemoteOnly {
            return Ok(FallbackPlacement::Denied(
                remote_denial.unwrap_or(DenyReason::FallbackForbidden),
            ));
        }
        if !request.needs.labels.is_empty() || request.image.is_some() {
            return Ok(FallbackPlacement::Denied(
                remote_denial.unwrap_or(DenyReason::UnmetCapability),
            ));
        }
        let host_matches = request
            .platform
            .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH));
        if host_matches && targets.host_meets(&request.needs) {
            return Ok(FallbackPlacement::Native);
        }
        let container = targets.profile(self.state_dir(), &request.platform)?;
        candidates.extend(container.candidates);
        let reason = match container.profile {
            Some(profile) if !request.needs.needs_gpu() => {
                return Ok(FallbackPlacement::Container(profile));
            }
            Some(_) => DenyReason::UnmetCapability,
            None if host_matches => DenyReason::UnmetCapability,
            None => DenyReason::NoMatchingPlatform,
        };
        Ok(FallbackPlacement::Denied(remote_denial.unwrap_or(reason)))
    }

    /// Execute a locally placed native run in the owner's checkout (or its
    /// `cwd` subdirectory), enforcing `budget` across `prepare` and `command`.
    /// Refuses non-empty `outputs`, `outputs_max_bytes`, `secrets`,
    /// `container_project`, a named `image` or a zero `budget` as usage errors.
    pub fn run_local(&self, request: &RunRequest) -> Result<RunResult> {
        if request.fallback == Fallback::RemoteOnly {
            return Err(crate::Error::refused(
                "local execution is forbidden when fallback is remote_only",
            ));
        }
        if request.image.is_some() {
            return Err(crate::Error::usage(
                "image profiles require remote execution",
            ));
        }
        if request.budget.is_zero() {
            return Err(crate::Error::usage("budget must be positive"));
        }
        if !request.outputs.is_empty() || request.outputs_max_bytes.is_some() {
            return Err(crate::Error::usage(
                "outputs are not supported by local native runs",
            ));
        }
        if !request.secrets.is_empty() {
            return Err(crate::Error::usage(
                "secrets are not supported by local native runs",
            ));
        }
        if request.container_project.is_some() {
            return Err(crate::Error::usage(
                "container_project is not supported by local native runs",
            ));
        }
        let cwd = validate_cwd(request.cwd.as_deref())?;
        request
            .version
            .validate_phases(request.prepare.as_deref(), request.command_offline)?;
        request.version.validate_submodules(request.submodules)?;
        if request.command.is_empty() || request.command[0].trim().is_empty() {
            return Err(crate::Error::usage("command argv must not be empty"));
        }
        request.owner.validate()?;

        let checkout = match &request.owner {
            RunOwner::Checkout(path) => path.clone(),
            RunOwner::Worktree(_) => {
                return Err(crate::Error::usage(
                    "worktree pools have been removed; pass a checkout path",
                ));
            }
        };
        let work_dir = resolve_cwd(&checkout, cwd.as_deref())?;

        let started_ms = self.core.clock.now_unix_ms();
        let deadline = std::time::Instant::now() + request.budget;
        let mut failed_stage = None;
        let outcome = if let Some(prepare) = request.prepare.as_deref() {
            let prep = self.spawn_local_phase(request, &work_dir, prepare, deadline)?;
            if prep != (RunOutcome::Exited { code: 0 }) {
                failed_stage = Some(RunStage::Preparing);
                prep
            } else {
                self.spawn_local_phase(request, &work_dir, &request.command, deadline)?
            }
        } else {
            self.spawn_local_phase(request, &work_dir, &request.command, deadline)?
        };
        let finished_ms = self.core.clock.now_unix_ms();

        Ok(RunResult {
            machine: "local".to_owned(),
            platform: Platform {
                os: std::env::consts::OS.to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
            },
            repo: request.source.repo.clone(),
            base: request.source.base.clone(),
            patch_digest: None,
            tree: request.source.tree.clone(),
            toolchain: None,
            command: request.command.clone(),
            cwd,
            started_ms,
            finished_ms,
            waking_ms: None,
            outcome,
            failed_stage,
            log: LogRef {
                digest: String::new(),
                location: String::new(),
            },
            area: None,
            outputs: Vec::new(),
            source_mode: None,
            image: None,
            mode: None,
            labels: Vec::new(),
        })
    }

    fn spawn_local_phase(
        &self,
        request: &RunRequest,
        work_dir: &Path,
        argv: &[String],
        deadline: std::time::Instant,
    ) -> Result<RunOutcome> {
        use std::os::unix::process::CommandExt;
        use std::process::Command;
        use std::time::{Duration, Instant};

        let Some((program, args)) = argv.split_first() else {
            return Err(crate::Error::usage("command argv must not be empty"));
        };
        if Instant::now() >= deadline {
            return Ok(RunOutcome::BudgetExpired);
        }
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(work_dir)
            .envs(&request.env)
            .process_group(0);

        let mut child = match &request.owner {
            RunOwner::Worktree(_) => {
                return Err(crate::Error::usage(
                    "worktree pools have been removed; pass a checkout path",
                ));
            }
            RunOwner::Checkout(_) => cmd
                .spawn()
                .map_err(|error| crate::Error::io("cannot spawn", Path::new(program), &error))?,
        };
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| crate::Error::io("cannot wait on", Path::new(program), &error))?
            {
                return Ok(exit_status_to_outcome(status));
            }
            let now = Instant::now();
            if now >= deadline {
                crate::os::kill_process_group(&mut child);
                return Ok(RunOutcome::BudgetExpired);
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
        }
    }
}

fn exit_status_to_outcome(status: std::process::ExitStatus) -> RunOutcome {
    use std::os::unix::process::ExitStatusExt;
    if let Some(code) = status.code() {
        return RunOutcome::Exited { code };
    }
    if let Some(signal) = status.signal() {
        return RunOutcome::Signalled { signal };
    }
    RunOutcome::Unknown
}
