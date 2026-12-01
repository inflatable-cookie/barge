//! Platform requests, placement and execution evidence. The initiator
//! executes a local resolution and records its result.

mod display;
mod display_choice;
mod machine_state;
mod machines;
mod outputs;
mod platform;
mod targets;
mod wait;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::container::{
    ContainerClass, ContainerLease, ContainerLeaseOutcome, ContainerLeaseRequest,
};
use crate::{os, root, Barge, Result};

use self::machine_state::Unavailable;
use self::targets::Targets;
use self::wait::{Queue, Waiter};

pub use crate::container::ContainerOwner as RunOwner;
pub use display::{
    DefaultDisplay, DisplayChoice, DisplayLease, DisplayLock, DisplayUnavailable, LockState,
    OperatorChoice,
};
pub use display_choice::{AccountDisplayChoice, DisplayAnswer, PendingDisplayChoice};
pub use machines::{
    MachineEndReason, MachineHold, MachineLease, MachineLeaseStatus, MachineStatus,
};
pub use outputs::{
    missing_outputs, validate_output_path, validate_outputs, OutputRecord, OutputSpec, OutputStatus,
};
pub use platform::PlatformConstraint;

/// A request for a platform and its minimum capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    /// Omitted means `local`.
    #[serde(default)]
    pub platform: PlatformConstraint,
    #[serde(default)]
    pub needs: Capabilities,
    pub source: RunSource,
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    pub os: String,
    pub arch: String,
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
}

impl Capabilities {
    fn met_by_host(&self) -> bool {
        !self.needs_gpu()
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
    /// Uploaded and unpacked as a tree archive without `.git` (shallow checkout fallback).
    Archive,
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
    LocalNative,
    LocalDisplay { lease: DisplayLease },
    LocalContainer { lease: ContainerLease },
    Remote { lease: MachineLease },
    Denied { reason: DenyReason },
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
    LocalNative,
    LocalDisplay,
    LocalContainer { profile: String },
    Remote { machine: String },
    Denied { reason: DenyReason },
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
    pub started_ms: u64,
    pub finished_ms: u64,
    pub waking_ms: Option<u64>,
    pub outcome: RunOutcome,
    pub log: LogRef,
    pub area: Option<AreaUse>,
    /// One record per declared output, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputRecord>,
    /// How a remote run's source tree was synced (`bundle` or `archive`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mode: Option<RunSourceMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunOutcome {
    Exited { code: i32 },
    Signalled { signal: i32 },
    Infrastructure { stage: RunStage, reason: String },
    Cancelled,
    BudgetExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStage {
    Connecting,
    Waking,
    Syncing,
    Toolchain,
    Running,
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
    /// Resolve a run and hold a worker lease for a remote machine or local
    /// container. `None` returns immediately when full.
    pub fn run_resolve(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
    ) -> Result<Resolution> {
        self.run_resolve_with_display(
            request,
            wait,
            progress,
            &DefaultDisplay,
            &AccountDisplayChoice::new(self.clone()),
        )
    }

    /// Resolve using an injected console probe and operator choice provider.
    pub fn run_resolve_with_display(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
        choice: &dyn OperatorChoice,
    ) -> Result<Resolution> {
        if request.platform == PlatformConstraint::Local {
            return self.resolve_local(request, wait, progress, lock, choice);
        }
        let mut targets = Targets::read(self.state_dir())?;
        if request.needs.display {
            return self.resolve_display(request, targets, wait, progress, lock, choice);
        }
        let (unavailable, waited) = if request.fallback == Fallback::LocalOnly {
            (Unavailable::NoMatch, Duration::ZERO)
        } else {
            // A host that matches and meets the needs runs the work now rather
            // than wait for a busy machine. A free machine still wins above.
            let wait = if self.host_takes_over(request) {
                Duration::ZERO
            } else {
                wait.unwrap_or_default()
            };
            let (remote, waited) = self.resolve_remote(request, &mut targets, wait, progress)?;
            let unavailable = match remote {
                Ok(lease) => return Ok(Resolution::Remote { lease }),
                Err(unavailable) => unavailable,
            };
            (unavailable, waited)
        };
        let profile = match self.fallback_placement(request, &targets, unavailable)? {
            FallbackPlacement::Native => return Ok(Resolution::LocalNative),
            FallbackPlacement::Denied(reason) => return Ok(Resolution::Denied { reason }),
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
            ContainerLeaseOutcome::Leased(lease) => Resolution::LocalContainer { lease },
            ContainerLeaseOutcome::Full {
                profile,
                max,
                active,
            } => Resolution::Denied {
                reason: DenyReason::ProfileFull {
                    profile,
                    max,
                    active,
                },
            },
            ContainerLeaseOutcome::NotManaged => Resolution::Denied {
                reason: DenyReason::NoMatchingPlatform,
            },
        })
    }

    /// Preview placement without taking a lease or opening the source files.
    pub fn run_preview(&self, request: &RunRequest) -> Result<RunPreview> {
        self.run_preview_with_display(request, &DefaultDisplay, &DefaultDisplay)
    }

    /// Preview using an injected console probe and operator choice provider.
    pub fn run_preview_with_display(
        &self,
        request: &RunRequest,
        lock: &dyn DisplayLock,
        choice: &dyn OperatorChoice,
    ) -> Result<RunPreview> {
        if request.platform == PlatformConstraint::Local {
            return self.preview_local(request, lock, choice);
        }
        let targets = Targets::read(self.state_dir())?;
        if request.needs.display {
            return self.preview_display(request, &targets, lock, choice);
        }
        let unavailable = if request.fallback == Fallback::LocalOnly {
            Unavailable::NoMatch
        } else {
            match self.preview_remote(request, &targets)? {
                Ok(machine) => {
                    return Ok(RunPreview::Remote {
                        machine: machine.to_owned(),
                    })
                }
                Err(unavailable) => unavailable,
            }
        };
        Ok(
            match self.fallback_placement(request, &targets, unavailable)? {
                FallbackPlacement::Native => RunPreview::LocalNative,
                FallbackPlacement::Denied(reason) => RunPreview::Denied { reason },
                FallbackPlacement::Container(profile) => RunPreview::LocalContainer { profile },
            },
        )
    }

    /// `local` runs on this machine. Without a display need it takes no lease
    /// and reads no targets. With one, it considers only the host display, as
    /// `Fallback::LocalOnly` does. Unlike `LocalOnly`, it never uses a container.
    fn resolve_local(
        &self,
        request: &RunRequest,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
        choice: &dyn OperatorChoice,
    ) -> Result<Resolution> {
        if request.fallback == Fallback::RemoteOnly {
            return Ok(Resolution::Denied {
                reason: DenyReason::FallbackForbidden,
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
                choice,
            );
        }
        Ok(if request.needs.met_by_host() {
            Resolution::LocalNative
        } else {
            Resolution::Denied {
                reason: DenyReason::UnmetCapability,
            }
        })
    }

    fn preview_local(
        &self,
        request: &RunRequest,
        lock: &dyn DisplayLock,
        choice: &dyn OperatorChoice,
    ) -> Result<RunPreview> {
        if request.fallback == Fallback::RemoteOnly {
            return Ok(RunPreview::Denied {
                reason: DenyReason::FallbackForbidden,
            });
        }
        if request.needs.display {
            let targets = Targets::read(self.state_dir())?;
            return self.preview_display(&host_only(request), &targets, lock, choice);
        }
        Ok(if request.needs.met_by_host() {
            RunPreview::LocalNative
        } else {
            RunPreview::Denied {
                reason: DenyReason::UnmetCapability,
            }
        })
    }

    /// Whether the host takes a local-allowed request now, instead of waiting
    /// for a busy matching machine.
    fn host_takes_over(&self, request: &RunRequest) -> bool {
        request.fallback == Fallback::LocalAllowed
            && request
                .platform
                .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH))
            && request.needs.met_by_host()
    }

    fn fallback_placement(
        &self,
        request: &RunRequest,
        targets: &Targets,
        unavailable: Unavailable,
    ) -> Result<FallbackPlacement> {
        let remote_denial = if request.fallback == Fallback::LocalOnly {
            None
        } else {
            unavailable.denial().or_else(|| {
                targets
                    .remote_platform_matches(&request.platform)
                    .then_some(DenyReason::UnmetCapability)
            })
        };
        if request.fallback == Fallback::RemoteOnly {
            return Ok(FallbackPlacement::Denied(
                remote_denial.unwrap_or(DenyReason::FallbackForbidden),
            ));
        }
        let host_matches = request
            .platform
            .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH));
        if host_matches && request.needs.met_by_host() {
            return Ok(FallbackPlacement::Native);
        }
        let container = targets.profile(self.state_dir(), &request.platform)?;
        let reason = match container {
            Some(profile) if !request.needs.needs_gpu() => {
                return Ok(FallbackPlacement::Container(profile));
            }
            Some(_) => DenyReason::UnmetCapability,
            None if host_matches => DenyReason::UnmetCapability,
            None => DenyReason::NoMatchingPlatform,
        };
        Ok(FallbackPlacement::Denied(remote_denial.unwrap_or(reason)))
    }
}
