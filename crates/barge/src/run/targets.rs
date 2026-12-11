//! Operator-declared remote machines and local container profiles.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::placement::{CandidateNote, CandidateStatus};
use super::{Capabilities, Platform, PlatformConstraint, RunPhase, RunRequest};
use crate::container::read_profiles;
use crate::state::validate_name;
use crate::{Error, Result};

const GIB_F64: f64 = 1_073_741_824.0;

/// Operator policy for the on-demand Git credential relay on a remote target,
/// declared as `git_relay` in `run-targets.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRelayPolicy {
    /// Explicitly disabled (`"git_relay": false`).
    Disabled,
    /// Enabled with optional overrides (`"git_relay": true` or
    /// `{"hosts": [...], "phases": [...]}`).
    Configured {
        /// Allowed hosts; `None` defaults to the source repository host plus `github.com`.
        hosts: Option<Vec<String>>,
        /// Allowed phases; `None` defaults to `["prepare"]`.
        phases: Option<Vec<RunPhase>>,
        /// Repositories the relay answers for besides the ones the run's source
        /// declares, as `host/path`; a trailing `/` covers an owner.
        repos: Vec<String>,
    },
}

/// Read the operator-configured `git_relay` policy for `machine` from
/// `run-targets.json` in `state`. Returns `Ok(None)` when the file, machine, or
/// `git_relay` field is absent.
pub fn read_git_relay_policy(state: &Path, machine: &str) -> Result<Option<GitRelayPolicy>> {
    let targets = Targets::read(state)?;
    Ok(targets.git_relay_policies.get(machine).cloned())
}

/// An owned, read-only view of the account's declared run targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RunTargetsView {
    remote: Vec<RemoteRunTargetView>,
    skipped_remote: Vec<SkippedRemoteTargetView>,
    local_container: Vec<LocalContainerTargetView>,
    host_display: bool,
}

impl RunTargetsView {
    /// Remote targets Barge can use for placement.
    pub fn remote_targets(&self) -> &[RemoteRunTargetView] {
        &self.remote
    }

    /// Remote targets skipped because they contain fields this Barge cannot read.
    pub fn skipped_remote_targets(&self) -> &[SkippedRemoteTargetView] {
        &self.skipped_remote
    }

    /// Declared local container profiles and their accepted platforms.
    pub fn local_container_targets(&self) -> &[LocalContainerTargetView] {
        &self.local_container
    }

    /// Whether the host is declared available for display runs.
    pub fn host_display(&self) -> bool {
        self.host_display
    }
}

/// A remote machine target that Barge can use for placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RemoteRunTargetView {
    machine: String,
    platform: String,
    max: u32,
    display_only: bool,
    capabilities: RunTargetCapabilitiesView,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_relay_enabled: Option<bool>,
}

impl RemoteRunTargetView {
    /// The machine identifier from `run-targets.json`.
    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// The target's canonical `os-arch` platform.
    pub fn platform(&self) -> &str {
        &self.platform
    }

    /// The number of worker slots declared for this machine.
    pub fn max(&self) -> u32 {
        self.max
    }

    /// Whether this target is considered only for display requests.
    pub fn display_only(&self) -> bool {
        self.display_only
    }

    /// The target's declared capability summary.
    pub fn capabilities(&self) -> &RunTargetCapabilitiesView {
        &self.capabilities
    }

    /// Explicit relay policy, if configured; `None` leaves it to the machine-mode default.
    pub fn git_relay_enabled(&self) -> Option<bool> {
        self.git_relay_enabled
    }
}

/// Resource capabilities declared for a remote run target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RunTargetCapabilitiesView {
    cores: u32,
    memory_gib: u64,
    gpu: bool,
    vram_gib: u64,
    display: bool,
}

impl RunTargetCapabilitiesView {
    /// The declared number of CPU cores.
    pub fn cores(&self) -> u32 {
        self.cores
    }

    /// The declared memory in whole GiB.
    pub fn memory_gib(&self) -> u64 {
        self.memory_gib
    }

    /// Whether the target declares a GPU.
    pub fn gpu(&self) -> bool {
        self.gpu
    }

    /// The declared video memory in whole GiB.
    pub fn vram_gib(&self) -> u64 {
        self.vram_gib
    }

    /// Whether the target declares a display.
    pub fn display(&self) -> bool {
        self.display
    }
}

/// A remote target skipped because it contains an unknown field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SkippedRemoteTargetView {
    machine: String,
    note: String,
}

impl SkippedRemoteTargetView {
    /// The machine identifier from the skipped entry.
    pub fn machine(&self) -> &str {
        &self.machine
    }

    /// Why Barge skipped the entry.
    pub fn note(&self) -> &str {
        &self.note
    }
}

/// A local container profile and its declared platforms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct LocalContainerTargetView {
    name: String,
    platforms: Vec<String>,
}

impl LocalContainerTargetView {
    /// The container profile name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The declared platform strings.
    pub fn platforms(&self) -> &[String] {
        &self.platforms
    }
}

/// Policy for placing runs on a remote machine while an interactive user is active.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhenUserActive {
    /// Skip this remote target while a user is active (default).
    #[default]
    Skip,
    /// Allow runs on this remote target even while a user is active.
    Allow,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Targets {
    host: HostTarget,
    local_container: Vec<ContainerTarget>,
    remote: Vec<RemoteTarget>,
    #[serde(skip)]
    skipped_remote: Vec<CandidateNote>,
    #[serde(skip)]
    git_relay_policies: BTreeMap<String, GitRelayPolicy>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct HostTarget {
    display: bool,
    gpu: bool,
    vram_gib: u64,
    #[serde(flatten)]
    unknown_fields: UnknownFields,
}

#[derive(Debug, Deserialize)]
struct ContainerTarget {
    profile: String,
    platforms: Vec<String>,
    #[serde(flatten)]
    unknown_fields: UnknownFields,
}

#[derive(Debug, Deserialize)]
pub(super) struct RemoteTarget {
    pub(super) machine: String,
    pub(super) max: u32,
    #[serde(deserialize_with = "remote_platform")]
    pub(super) platform: Platform,
    #[serde(default)]
    pub(super) capabilities: RemoteCapabilities,
    /// Restrict this target to requests that need a display.
    #[serde(default)]
    pub(super) display_only: bool,
    #[serde(default)]
    pub(super) min_available_gib: Option<f64>,
    #[serde(default)]
    pub(super) when_user_active: WhenUserActive,
    #[serde(default)]
    git_relay: Option<GitRelayConfig>,
    #[serde(flatten)]
    unknown_fields: UnknownFields,
}

type UnknownFields = BTreeMap<String, IgnoredAny>;

impl RemoteTarget {
    fn unknown_field(&self) -> Option<String> {
        self.unknown_fields
            .keys()
            .next()
            .cloned()
            .or_else(|| {
                self.capabilities
                    .unknown_fields
                    .keys()
                    .next()
                    .map(|key| format!("capabilities.{key}"))
            })
            .or_else(|| {
                self.git_relay.as_ref().and_then(|config| {
                    config
                        .unknown_fields
                        .keys()
                        .next()
                        .map(|key| format!("git_relay.{key}"))
                })
            })
    }
}

impl ContainerTarget {
    fn unknown_field(&self) -> Option<&str> {
        self.unknown_fields.keys().next().map(String::as_str)
    }
}

impl RemoteTarget {
    /// Effective minimum available memory floor in bytes.
    /// Defaults to `memory_gib / max / 2`, or `None` when `memory_gib` is absent.
    pub(super) fn effective_min_available_bytes(&self) -> Option<u64> {
        if let Some(gib) = self.min_available_gib {
            return Some((gib * GIB_F64).round() as u64);
        }
        if self.capabilities.memory_gib > 0 && self.max > 0 {
            let default_gib = (self.capabilities.memory_gib as f64) / f64::from(self.max) / 2.0;
            return Some((default_gib * GIB_F64).round() as u64);
        }
        None
    }

    /// Static capability tuple used as a tie-breaker after live metrics.
    pub(super) fn static_rank(&self) -> (u32, u64, bool, u64) {
        (
            self.capabilities.cores,
            self.capabilities.memory_gib,
            self.capabilities.gpu,
            self.capabilities.vram_gib,
        )
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct RemoteCapabilities {
    pub(super) cores: u32,
    pub(super) memory_gib: u64,
    pub(super) gpu: bool,
    pub(super) vram_gib: u64,
    pub(super) display: bool,
    #[serde(flatten)]
    unknown_fields: UnknownFields,
}

#[derive(Debug)]
struct GitRelayConfig {
    policy: GitRelayPolicy,
    unknown_fields: UnknownFields,
}

impl RemoteCapabilities {
    fn meets(&self, needs: &Capabilities) -> bool {
        const GIB: u64 = 1024 * 1024 * 1024;
        (!needs.display || self.display)
            && self.cores >= needs.min_cores.unwrap_or_default()
            && self.memory_gib >= needs.min_memory_bytes.unwrap_or_default().div_ceil(GIB)
            && (!needs.needs_gpu() || self.gpu)
            && self.vram_gib >= needs.min_vram_bytes.unwrap_or_default().div_ceil(GIB)
    }
}

impl Targets {
    pub(super) fn read(state: &Path) -> Result<Self> {
        Ok(Self::read_if_present(state)?.unwrap_or_default())
    }

    pub(super) fn read_if_present(state: &Path) -> Result<Option<Self>> {
        let path = targets_path(state);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io("cannot read", &path, &error)),
        };
        let mut targets: Self =
            serde_json::from_slice(&bytes).map_err(|error| invalid(&path, error))?;
        let mut machines = BTreeSet::new();
        let mut remote = Vec::with_capacity(targets.remote.len());
        let mut skipped_remote = Vec::new();
        let mut git_relay_policies = BTreeMap::new();
        for target in targets.remote {
            validate_machine(&target.machine).map_err(|error| invalid(&path, error))?;
            if target.display_only && !target.capabilities.display {
                return Err(invalid(
                    &path,
                    format_args!(
                        "machine {:?} sets display_only but does not declare capabilities.display: true",
                        target.machine
                    ),
                ));
            }
            if let Some(GitRelayConfig {
                policy:
                    GitRelayPolicy::Configured {
                        phases: Some(phases),
                        ..
                    },
                ..
            }) = &target.git_relay
            {
                if phases.contains(&RunPhase::Unknown) {
                    return Err(invalid(
                        &path,
                        format_args!(
                            "machine {:?} has an unknown git_relay phase",
                            target.machine
                        ),
                    ));
                }
            }
            if let Some(gib) = target.min_available_gib {
                if !gib.is_finite() || gib < 0.0 {
                    return Err(invalid(
                        &path,
                        format_args!(
                            "machine {:?} has invalid min_available_gib {gib}",
                            target.machine
                        ),
                    ));
                }
            }
            if !machines.insert(target.machine.clone()) {
                return Err(invalid(
                    &path,
                    format_args!("machine {:?} is declared twice", target.machine),
                ));
            }
            if let Some(GitRelayConfig {
                policy:
                    GitRelayPolicy::Configured {
                        hosts: Some(hosts), ..
                    },
                ..
            }) = &target.git_relay
            {
                for host in hosts {
                    validate_relay_host(host).map_err(|error| invalid(&path, error))?;
                }
            }
            if let Some(GitRelayConfig {
                policy: GitRelayPolicy::Configured { repos, .. },
                ..
            }) = &target.git_relay
            {
                for repo in repos {
                    validate_relay_repo(repo).map_err(|error| invalid(&path, error))?;
                }
            }
            if let Some(config) = &target.git_relay {
                let policy = if config.unknown_fields.is_empty() {
                    config.policy.clone()
                } else {
                    GitRelayPolicy::Disabled
                };
                git_relay_policies.insert(target.machine.clone(), policy);
            }
            if let Some(field) = target.unknown_field() {
                skipped_remote.push(CandidateNote {
                    target: target.machine.clone(),
                    status: CandidateStatus::Skipped,
                    note: skipped_field_note(&field),
                });
            } else {
                remote.push(target);
            }
        }
        targets.remote = remote;
        targets.skipped_remote = skipped_remote;
        targets.git_relay_policies = git_relay_policies;
        Ok(Some(targets))
    }

    pub(super) fn view(&self, state: &Path) -> Result<RunTargetsView> {
        let path = targets_path(state);
        let remote = self
            .remote
            .iter()
            .map(|target| RemoteRunTargetView {
                machine: target.machine.clone(),
                platform: format!("{}-{}", target.platform.os, target.platform.arch),
                max: target.max,
                display_only: target.display_only,
                capabilities: RunTargetCapabilitiesView {
                    cores: target.capabilities.cores,
                    memory_gib: target.capabilities.memory_gib,
                    gpu: target.capabilities.gpu,
                    vram_gib: target.capabilities.vram_gib,
                    display: target.capabilities.display,
                },
                git_relay_enabled: target
                    .git_relay
                    .as_ref()
                    .map(|config| matches!(&config.policy, GitRelayPolicy::Configured { .. })),
            })
            .collect();
        let skipped_remote = self
            .skipped_remote
            .iter()
            .map(|candidate| SkippedRemoteTargetView {
                machine: candidate.target.clone(),
                note: candidate.note.clone(),
            })
            .collect();
        let mut local_container = Vec::new();
        for target in &self.local_container {
            validate_name("container profile", &target.profile)
                .map_err(|error| invalid(&path, error))?;
            for platform in &target.platforms {
                container_platform(platform).map_err(|error| invalid(&path, error))?;
            }
            if target.unknown_field().is_some() {
                continue;
            }
            local_container.push(LocalContainerTargetView {
                name: target.profile.clone(),
                platforms: target.platforms.clone(),
            });
        }

        Ok(RunTargetsView {
            remote,
            skipped_remote,
            local_container,
            host_display: self.host_display(),
        })
    }

    pub(super) fn host_meets(&self, needs: &Capabilities) -> bool {
        needs.met_by_host(self.host.gpu, self.host.vram_gib)
    }

    pub(super) fn host_capability_candidate(&self, needs: &Capabilities) -> Option<CandidateNote> {
        if needs.needs_gpu() && !self.host.gpu {
            Some(CandidateNote {
                target: "host".to_owned(),
                status: CandidateStatus::Skipped,
                note: "gpu not declared".to_owned(),
            })
        } else if needs.min_vram_bytes.unwrap_or_default()
            > self.host.vram_gib.saturating_mul(1024 * 1024 * 1024)
        {
            Some(CandidateNote {
                target: "host".to_owned(),
                status: CandidateStatus::Skipped,
                note: "insufficient declared vram".to_owned(),
            })
        } else {
            None
        }
    }

    pub(super) fn host_display(&self) -> bool {
        self.host.display && self.host.unknown_fields.is_empty()
    }

    pub(super) fn host_display_candidate(&self) -> Option<CandidateNote> {
        self.host
            .unknown_fields
            .keys()
            .next()
            .map(|field| CandidateNote {
                target: "host".to_owned(),
                status: CandidateStatus::Skipped,
                note: skipped_field_note(field),
            })
    }

    pub(super) fn unmatched_remote_candidates(&self, request: &RunRequest) -> Vec<CandidateNote> {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut candidates = self.skipped_remote.clone();
        candidates.extend(self.remote.iter().filter_map(|target| {
            if !request.platform.matches(&target.platform)
                || (target.display_only && !request.needs.display)
            {
                return None;
            }
            let note = if request.needs.needs_gpu() && !target.capabilities.gpu {
                "lacks gpu"
            } else if target.capabilities.vram_gib
                < request
                    .needs
                    .min_vram_bytes
                    .unwrap_or_default()
                    .div_ceil(GIB)
            {
                "lacks vram"
            } else {
                return None;
            };
            Some(CandidateNote {
                target: target.machine.clone(),
                status: CandidateStatus::Skipped,
                note: note.to_owned(),
            })
        }));
        candidates
    }

    pub(super) fn matching_remote<'a>(
        &'a self,
        request: &'a RunRequest,
    ) -> impl Iterator<Item = &'a RemoteTarget> {
        self.remote.iter().filter(|target| {
            request.platform.matches(&target.platform)
                && (!target.display_only || request.needs.display)
                && target.capabilities.meets(&request.needs)
        })
    }

    pub(super) fn remote_platform_matches(&self, request: &RunRequest) -> bool {
        self.remote.iter().any(|target| {
            request.platform.matches(&target.platform)
                && (!target.display_only || request.needs.display)
        })
    }

    pub(super) fn profile(
        &self,
        state: &Path,
        constraint: &PlatformConstraint,
    ) -> Result<ContainerSelection> {
        let path = targets_path(state);
        let mut matching = Vec::new();
        let mut candidates = Vec::new();
        for target in &self.local_container {
            validate_name("container profile", &target.profile)
                .map_err(|error| invalid(&path, error))?;
            let mut matches = false;
            for platform in &target.platforms {
                let (os, arch) = match container_platform(platform) {
                    Ok(ContainerPlatform::Exact { os, arch }) => (os, Some(arch)),
                    Ok(ContainerPlatform::Os(os)) => (os, None),
                    Err(error) => return Err(invalid(&path, error)),
                };
                matches |= constraint.matches_target(&os, arch.as_deref());
            }
            if matches {
                if let Some(field) = target.unknown_field() {
                    candidates.push(CandidateNote {
                        target: target.profile.clone(),
                        status: CandidateStatus::Skipped,
                        note: skipped_field_note(field),
                    });
                } else {
                    matching.push(&target.profile);
                }
            }
        }
        let profile = if matching.is_empty() {
            None
        } else {
            let managed = read_profiles(state)?;
            matching
                .into_iter()
                .find(|profile| managed.contains_key(*profile))
                .cloned()
        };
        Ok(ContainerSelection {
            profile,
            candidates,
        })
    }
}

pub(super) struct ContainerSelection {
    pub(super) profile: Option<String>,
    pub(super) candidates: Vec<CandidateNote>,
}

fn skipped_field_note(field: &str) -> String {
    format!("run-targets field {field:?} needs a newer Barge")
}

pub(super) fn validate_machine(machine: &str) -> Result<()> {
    if machine.trim().is_empty() {
        return Err(Error::usage("machine ID must not be empty"));
    }
    Ok(())
}

fn targets_path(state: &Path) -> PathBuf {
    state.join("run-targets.json")
}

fn invalid(path: &Path, error: impl std::fmt::Display) -> Error {
    Error::unknown_state(format!("invalid {}: {error}", path.display()))
}

/// A container profile's platforms: an `os-arch` pair, or an OS with any
/// architecture. Targets use the same grammar as requests.
enum ContainerPlatform {
    Exact { os: String, arch: String },
    Os(String),
}

fn container_platform(platform: &str) -> Result<ContainerPlatform> {
    match platform.parse::<PlatformConstraint>()? {
        PlatformConstraint::Exact { os, arch } => Ok(ContainerPlatform::Exact { os, arch }),
        PlatformConstraint::Os(os) => Ok(ContainerPlatform::Os(os)),
        _ => Err(Error::usage(format!(
            "container platform {platform:?} needs an OS, such as linux-any"
        ))),
    }
}

fn remote_platform<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Platform, D::Error> {
    let platform = String::deserialize(input)?;
    match platform.parse::<PlatformConstraint>() {
        Ok(PlatformConstraint::Exact { os, arch }) => Ok(Platform { os, arch }),
        Ok(_) => Err(serde::de::Error::custom(
            "remote target needs a concrete os-arch platform",
        )),
        Err(error) => Err(serde::de::Error::custom(error)),
    }
}

fn validate_relay_host(host: &str) -> Result<()> {
    if host.is_empty()
        || host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || host.contains("://")
        || host.contains('/')
        || host.contains('@')
    {
        return Err(Error::usage(format!(
            "git_relay host {host:?} must be a bare hostname (optionally with :port)"
        )));
    }
    Ok(())
}

fn validate_relay_repo(repo: &str) -> Result<()> {
    let refused = || {
        Error::usage(format!(
            "git_relay repo {repo:?} must be a host and a repository path, such as github.com/owner/repo"
        ))
    };
    let (host, path) = repo.split_once('/').ok_or_else(refused)?;
    if path.is_empty()
        || path.starts_with('/')
        || path.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || path.contains(['?', '#', '\\'])
        || path.contains("..")
    {
        return Err(refused());
    }
    validate_relay_host(host)
}

#[derive(Deserialize)]
struct GitRelayObject {
    #[serde(default)]
    hosts: Option<Vec<String>>,
    #[serde(default)]
    phases: Option<Vec<RunPhase>>,
    #[serde(default)]
    repos: Vec<String>,
    #[serde(flatten)]
    unknown_fields: UnknownFields,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GitRelayRaw {
    Flag(bool),
    Object(GitRelayObject),
}

impl<'de> Deserialize<'de> for GitRelayConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let (policy, unknown_fields) = match GitRelayRaw::deserialize(deserializer)? {
            GitRelayRaw::Flag(false) => (GitRelayPolicy::Disabled, UnknownFields::new()),
            GitRelayRaw::Flag(true) => (
                GitRelayPolicy::Configured {
                    hosts: None,
                    phases: None,
                    repos: Vec::new(),
                },
                UnknownFields::new(),
            ),
            GitRelayRaw::Object(object) => (
                GitRelayPolicy::Configured {
                    hosts: object.hosts,
                    phases: object.phases,
                    repos: object.repos,
                },
                object.unknown_fields,
            ),
        };
        Ok(Self {
            policy,
            unknown_fields,
        })
    }
}
