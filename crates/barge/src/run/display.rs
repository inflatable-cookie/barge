//! Local display availability and its single cooperative reservation.

use std::time::{Duration, Instant};

use super::machine_state::{self, LeaseRecord, MachineState, SlotRecord};
use super::placement::{self, CandidateNote, RemoteStateProbe};
use super::{Resolution, RunPreview, RunRequest, Waiting};
use crate::lease_owner::{CheckoutLocation, OwnerState};
use crate::{root, Barge, Error, Result};

/// Console session state. Unknown is unavailable for display work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    Locked,
    Unknown,
}

/// The host console probe, injectable by callers and tests.
pub trait DisplayLock {
    fn lock_state(&self) -> LockState;
}

/// The system console probe.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultDisplay;
impl DisplayLock for DefaultDisplay {
    fn lock_state(&self) -> LockState {
        crate::os::console_lock_state()
    }
}

/// A held host display reservation. Return its ID with `machine_return` after work stops.
/// Dropping it releases the hold explicitly, so a fork-inherited descriptor
/// cannot keep the host display reserved past the drop.
#[derive(Debug)]
#[must_use]
pub struct DisplayLease {
    pub(super) id: String,
    pub(super) _hold: crate::os::LockHold,
}
impl DisplayLease {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Why no display placement is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayUnavailable {
    HostLocked,
    HostBusy,
    NoDisplayTarget,
}

const POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostAvailability {
    Free,
    Locked,
    Busy,
    Unavailable,
}

impl HostAvailability {
    fn denial(self) -> DisplayUnavailable {
        match self {
            Self::Locked => DisplayUnavailable::HostLocked,
            Self::Busy => DisplayUnavailable::HostBusy,
            Self::Free | Self::Unavailable => DisplayUnavailable::NoDisplayTarget,
        }
    }
}

enum DisplayPlacement<'a> {
    Host(Vec<CandidateNote>),
    Remote(&'a str, String, Vec<CandidateNote>),
    Denied(DisplayUnavailable, Vec<CandidateNote>),
}

impl Barge {
    fn host_display_capable(request: &RunRequest, targets: &super::targets::Targets) -> bool {
        targets.host_display()
            && request.image.is_none()
            && request.fallback != super::Fallback::RemoteOnly
            && request
                .platform
                .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH))
            && targets.host_meets(&request.needs)
    }

    fn host_display_eligible(
        &self,
        request: &RunRequest,
        targets: &super::targets::Targets,
        lock: &dyn DisplayLock,
    ) -> bool {
        Self::host_display_capable(request, targets) && lock.lock_state() == LockState::Unlocked
    }

    fn host_availability(
        &self,
        request: &RunRequest,
        targets: &super::targets::Targets,
        lock: &dyn DisplayLock,
    ) -> Result<HostAvailability> {
        if !Self::host_display_capable(request, targets) {
            return Ok(HostAvailability::Unavailable);
        }
        Ok(match lock.lock_state() {
            LockState::Locked => HostAvailability::Locked,
            LockState::Unknown => HostAvailability::Unavailable,
            LockState::Unlocked => {
                let mut records = MachineState::read(self.state_dir())?;
                super::machines::reclaim_ended(self, &mut records);
                if records.host_display.is_some() {
                    HostAvailability::Busy
                } else {
                    HostAvailability::Free
                }
            }
        })
    }

    fn host_candidate(
        request: &RunRequest,
        targets: &super::targets::Targets,
    ) -> Option<CandidateNote> {
        targets
            .host_display_candidate()
            .or_else(|| targets.host_capability_candidate(&request.needs))
    }

    fn display_placement<'a>(
        &self,
        request: &'a RunRequest,
        targets: &'a super::targets::Targets,
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
    ) -> Result<DisplayPlacement<'a>> {
        let host = self.host_availability(request, targets, lock)?;
        let host_candidate = Self::host_candidate(request, targets);
        let mut candidates: Vec<CandidateNote> = host_candidate.iter().cloned().collect();
        let mut remote = if request.fallback == super::Fallback::LocalOnly {
            None
        } else {
            Some(self.preview_remote(request, targets, probe)?)
        };
        if let Some(remote) = &mut remote {
            if let Some(candidate) = host_candidate {
                remote.candidates.push(candidate);
            }
            candidates.clone_from(&remote.candidates);
        }
        if let Some(remote) = remote {
            if let Ok((machine, why)) = remote.machine {
                return Ok(DisplayPlacement::Remote(machine, why, remote.candidates));
            }
        }
        if host == HostAvailability::Free {
            return Ok(DisplayPlacement::Host(candidates));
        }
        Ok(DisplayPlacement::Denied(host.denial(), candidates))
    }

    pub(super) fn preview_display(
        &self,
        request: &RunRequest,
        targets: &super::targets::Targets,
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
    ) -> Result<RunPreview> {
        Ok(
            match self.display_placement(request, targets, lock, probe)? {
                DisplayPlacement::Host(candidates) => RunPreview::LocalDisplay {
                    why: "local display".to_owned(),
                    candidates,
                },
                DisplayPlacement::Remote(machine, why, candidates) => RunPreview::Remote {
                    machine: machine.to_owned(),
                    why,
                    candidates,
                },
                DisplayPlacement::Denied(detail, candidates) => {
                    let reason = super::DenyReason::NoDisplayAvailable { detail };
                    let why = placement::explain_denied(&reason, &candidates);
                    RunPreview::Denied {
                        reason,
                        why,
                        candidates,
                    }
                }
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_display(
        &self,
        request: &RunRequest,
        mut targets: super::targets::Targets,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
    ) -> Result<Resolution> {
        let started = Instant::now();
        let limit = wait.unwrap_or_default();
        let mut waiter = None;
        loop {
            let mut candidates = Vec::new();
            let mut remote_full = false;
            if request.fallback != super::Fallback::LocalOnly {
                let remote = self
                    .resolve_remote(
                        request,
                        &mut targets,
                        Duration::ZERO,
                        progress,
                        probe,
                        false,
                    )?
                    .0;
                candidates = remote.candidates;
                if let Some(candidate) = Self::host_candidate(request, &targets) {
                    candidates.push(candidate);
                }
                match remote.lease {
                    Ok((lease, why)) => {
                        return Ok(Resolution::Remote {
                            lease,
                            why,
                            candidates,
                        })
                    }
                    Err(super::machine_state::Unavailable::Full { machine }) => {
                        remote_full = true;
                        if started.elapsed() < limit {
                            super::wait::Waiter::report(
                                &mut waiter,
                                self.state_dir(),
                                super::wait::Queue::Machine,
                                &machine,
                                progress,
                            );
                        }
                    }
                    Err(_) => {}
                }
            }
            if request.fallback == super::Fallback::LocalOnly {
                if let Some(candidate) = Self::host_candidate(request, &targets) {
                    candidates.push(candidate);
                }
            }
            // Only a full remote delays an otherwise available host.
            let wait_for_remote = remote_full && started.elapsed() < limit;
            if !wait_for_remote
                && self.host_availability(request, &targets, lock)? == HostAvailability::Free
            {
                if let Some(lease) = self.try_display_lease(request, lock)? {
                    return Ok(Resolution::LocalDisplay {
                        lease,
                        why: "local display".to_owned(),
                        candidates,
                    });
                }
            }
            if started.elapsed() >= limit {
                let detail = self.host_availability(request, &targets, lock)?.denial();
                let reason = super::DenyReason::NoDisplayAvailable { detail };
                let why = placement::explain_denied(&reason, &candidates);
                return Ok(Resolution::Denied {
                    reason,
                    why,
                    candidates,
                });
            }
            std::thread::sleep(POLL.min(limit.saturating_sub(started.elapsed())));
            targets = super::targets::Targets::read(self.state_dir())?;
        }
    }

    fn try_display_lease(
        &self,
        request: &RunRequest,
        lock: &dyn DisplayLock,
    ) -> Result<Option<DisplayLease>> {
        self.core.ensure_writable()?;
        let _guard = self.core.state.lock()?;
        let state = self.state_dir();
        let targets = super::targets::Targets::read(state)?;
        let mut records = MachineState::read(state)?;
        super::machines::persist_reclaimed(self, &mut records)?;
        if !self.host_display_eligible(request, &targets, lock) || records.host_display.is_some() {
            return Ok(None);
        }
        request.owner.validate()?;
        match request.owner.state(self, None)? {
            OwnerState::Live => {}
            OwnerState::Ended => return Err(Error::refused("display lease owner has ended")),
            OwnerState::Unknown(_) => return Err(Error::refused("display lease owner is unknown")),
        }
        let cwd = super::validate_cwd(request.cwd.as_deref())?;
        let record = LeaseRecord {
            id: root::mint_id()?,
            owner: request.owner.clone(),
            checkout_location: CheckoutLocation::capture(&request.owner)?,
            display: true,
            cwd,
            extra: crate::Extra::new(),
        };
        let hold = record.take_hold(state)?;
        let id = record.id.clone();
        records.host_display = Some(SlotRecord {
            repo: request.source.repo.clone(),
            lease: Some(record),
            extra: crate::Extra::new(),
        });
        if let Err(error) = records.write(state) {
            machine_state::remove_hold(state, &id);
            return Err(error);
        }
        Ok(Some(DisplayLease { id, _hold: hold }))
    }
}
