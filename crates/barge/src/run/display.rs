//! Local display availability and its single cooperative reservation.

use std::fs::File;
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
#[derive(Debug)]
#[must_use]
pub struct DisplayLease {
    pub(super) id: String,
    pub(super) _hold: File,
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
            LockState::Unlocked if MachineState::read(self.state_dir())?.host_display.is_some() => {
                HostAvailability::Busy
            }
            LockState::Unlocked => HostAvailability::Free,
        })
    }

    fn display_placement<'a>(
        &self,
        request: &'a RunRequest,
        targets: &'a super::targets::Targets,
        lock: &dyn DisplayLock,
        probe: &dyn RemoteStateProbe,
    ) -> Result<DisplayPlacement<'a>> {
        let host = self.host_availability(request, targets, lock)?;
        let host_candidate = targets
            .host_display_candidate()
            .or_else(|| targets.host_capability_candidate(&request.needs));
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
            // Preview and reservation share a decision; the reservation rechecks under the account lock.
            let placement = self.display_placement(request, &targets, lock, probe)?;
            let mut candidates = match &placement {
                DisplayPlacement::Host(candidates) => candidates.clone(),
                DisplayPlacement::Remote(_, _, candidates)
                | DisplayPlacement::Denied(_, candidates) => candidates.clone(),
            };
            let mut remote_full = candidates
                .iter()
                .any(|c| c.status == super::placement::CandidateStatus::Full);
            if matches!(placement, DisplayPlacement::Host(_))
                && (!remote_full || started.elapsed() >= limit)
            {
                if let Some(lease) = self.try_display_lease(request, lock)? {
                    return Ok(Resolution::LocalDisplay {
                        lease,
                        why: "local display".to_owned(),
                        candidates,
                    });
                }
            }
            let remote = if request.fallback == super::Fallback::LocalOnly {
                None
            } else {
                Some(
                    self.resolve_remote(
                        request,
                        &mut targets,
                        Duration::ZERO,
                        progress,
                        probe,
                        false,
                    )?
                    .0,
                )
            };
            if let Some(remote) = remote {
                remote_full = matches!(
                    remote.lease,
                    Err(super::machine_state::Unavailable::Full { .. })
                );
                if started.elapsed() < limit {
                    if let Err(super::machine_state::Unavailable::Full { machine }) = &remote.lease
                    {
                        super::wait::Waiter::report(
                            &mut waiter,
                            self.state_dir(),
                            super::wait::Queue::Machine,
                            machine,
                            progress,
                        );
                    }
                }
                candidates = remote.candidates;
                if let Some(candidate) = targets
                    .host_display_candidate()
                    .or_else(|| targets.host_capability_candidate(&request.needs))
                {
                    candidates.push(candidate);
                }
                if let Ok((lease, why)) = remote.lease {
                    return Ok(Resolution::Remote {
                        lease,
                        why,
                        candidates,
                    });
                }
            }
            // Another caller may take the chosen remote between preview and reservation.
            // Retry the host under the account lock before denying or waiting.
            if (!remote_full || started.elapsed() >= limit)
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
        if !self.host_display_eligible(request, &targets, lock) || records.host_display.is_some() {
            return Ok(None);
        }
        request.owner.validate()?;
        match request.owner.state(self, None)? {
            OwnerState::Live => {}
            OwnerState::Ended => return Err(Error::refused("display lease owner has ended")),
            OwnerState::Unknown => return Err(Error::refused("display lease owner is unknown")),
        }
        let cwd = super::validate_cwd(request.cwd.as_deref())?;
        let record = LeaseRecord {
            id: root::mint_id()?,
            owner: request.owner.clone(),
            checkout_location: CheckoutLocation::capture(&request.owner)?,
            display: true,
            cwd,
        };
        let hold = record.take_hold(state)?;
        let id = record.id.clone();
        records.host_display = Some(SlotRecord {
            repo: request.source.repo.clone(),
            lease: Some(record),
        });
        if let Err(error) = records.write(state) {
            machine_state::remove_hold(state, &id);
            return Err(error);
        }
        Ok(Some(DisplayLease { id, _hold: hold }))
    }
}
