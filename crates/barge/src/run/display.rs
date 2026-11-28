//! Local display availability and its single cooperative reservation.

use std::fs::File;
use std::time::{Duration, Instant};

use super::machine_state::{self, LeaseRecord, MachineState, SlotRecord};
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

/// Host or remote preference, when both display targets are available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayChoice {
    Host,
    Remote,
}

/// A choice provider must return within `timeout`; no answer selects the host.
pub trait OperatorChoice {
    fn choose(&self, timeout: Duration) -> Option<DisplayChoice>;
}

/// The system console and phase 1a default choice.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultDisplay;
impl DisplayLock for DefaultDisplay {
    fn lock_state(&self) -> LockState {
        crate::os::console_lock_state()
    }
}
impl OperatorChoice for DefaultDisplay {
    fn choose(&self, _: Duration) -> Option<DisplayChoice> {
        Some(DisplayChoice::Host)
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

const CHOICE_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(20);

impl Barge {
    fn host_display_eligible(
        &self,
        request: &RunRequest,
        targets: &super::targets::Targets,
        lock: &dyn DisplayLock,
    ) -> bool {
        targets.host_display()
            && request.fallback == super::Fallback::LocalAllowed
            && request
                .platform
                .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH))
            && request.needs.met_by_host()
            && lock.lock_state() == LockState::Unlocked
    }

    fn display_reason(
        &self,
        request: &RunRequest,
        targets: &super::targets::Targets,
        lock: &dyn DisplayLock,
        busy: bool,
    ) -> DisplayUnavailable {
        if busy {
            DisplayUnavailable::HostBusy
        } else if targets.host_display()
            && request.fallback == super::Fallback::LocalAllowed
            && request
                .platform
                .matches_target(std::env::consts::OS, Some(std::env::consts::ARCH))
            && request.needs.met_by_host()
            && lock.lock_state() == LockState::Locked
        {
            DisplayUnavailable::HostLocked
        } else {
            DisplayUnavailable::NoDisplayTarget
        }
    }

    pub(super) fn preview_display(
        &self,
        request: &RunRequest,
        targets: &super::targets::Targets,
        lock: &dyn DisplayLock,
        choice: &dyn OperatorChoice,
    ) -> Result<RunPreview> {
        let eligible = self.host_display_eligible(request, targets, lock);
        let busy = eligible && MachineState::read(self.state_dir())?.host_display.is_some();
        let remote = self.preview_remote(request, targets)?;
        let prefer_host = if eligible && !busy && targets.matching_remote(request).next().is_some()
        {
            choice.choose(CHOICE_TIMEOUT).unwrap_or(DisplayChoice::Host) == DisplayChoice::Host
        } else {
            true
        };
        if eligible && !busy && (prefer_host || remote.is_err()) {
            return Ok(RunPreview::LocalDisplay);
        }
        if let Ok(machine) = remote {
            return Ok(RunPreview::Remote {
                machine: machine.to_owned(),
            });
        }
        Ok(RunPreview::Denied {
            reason: super::DenyReason::NoDisplayAvailable {
                detail: self.display_reason(request, targets, lock, busy),
            },
        })
    }

    pub(super) fn resolve_display(
        &self,
        request: &RunRequest,
        mut targets: super::targets::Targets,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        lock: &dyn DisplayLock,
        choice: &dyn OperatorChoice,
    ) -> Result<Resolution> {
        let started = Instant::now();
        let limit = wait.unwrap_or_default();
        loop {
            // Selection is advisory; the reservation below rechecks under the account lock.
            let eligible = self.host_display_eligible(request, &targets, lock);
            let busy = eligible && MachineState::read(self.state_dir())?.host_display.is_some();
            let remote = self.preview_remote(request, &targets)?;
            let prefer_host =
                if eligible && !busy && targets.matching_remote(request).next().is_some() {
                    choice.choose(CHOICE_TIMEOUT).unwrap_or(DisplayChoice::Host)
                        == DisplayChoice::Host
                } else {
                    true
                };
            if eligible && !busy && (prefer_host || remote.is_err()) {
                if let Some(lease) = self.try_display_lease(request, lock)? {
                    return Ok(Resolution::LocalDisplay { lease });
                }
            }
            let (remote, _) =
                self.resolve_remote(request, &mut targets, Duration::ZERO, progress)?;
            if let Ok(lease) = remote {
                return Ok(Resolution::Remote { lease });
            }
            // A remote slot may have been taken after the preview. Use a still-free host.
            if eligible && !busy {
                if let Some(lease) = self.try_display_lease(request, lock)? {
                    return Ok(Resolution::LocalDisplay { lease });
                }
            }
            if started.elapsed() >= limit {
                let busy = self.host_display_eligible(request, &targets, lock)
                    && MachineState::read(self.state_dir())?.host_display.is_some();
                return Ok(Resolution::Denied {
                    reason: super::DenyReason::NoDisplayAvailable {
                        detail: self.display_reason(request, &targets, lock, busy),
                    },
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
        let record = LeaseRecord {
            id: root::mint_id()?,
            owner: request.owner.clone(),
            checkout_location: CheckoutLocation::capture(&request.owner)?,
            display: true,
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
