//! Per-profile reservations for container stacks. Consumers start and stop
//! stacks, then return their reservations.

mod profiles;
mod records;

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use self::records::LeaseRecord;
use crate::lease_owner::{CheckoutLocation, OwnerState};
use crate::state::{validate_name, StateDir};
use crate::{root, Barge, Error, Result};

pub use crate::lease_owner::ContainerOwner;

pub(crate) use profiles::read as read_profiles;

const POLL: Duration = Duration::from_millis(20);

/// Only worker stacks consume capacity. Interactive stacks last until owner end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerClass {
    Worker,
    Interactive,
}

/// A reservation request for one compose project in one runtime profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerLeaseRequest {
    pub profile: String,
    pub project: String,
    pub owner: ContainerOwner,
    pub class: ContainerClass,
    /// Hold the lease until the returned value is dropped.
    pub hold: bool,
    /// Capacity wait for a worker lease. `None` returns immediately when full.
    pub wait: Option<Duration>,
}

/// Capacity and management outcomes the consumer can handle directly.
#[derive(Debug)]
#[must_use]
pub enum ContainerLeaseOutcome {
    Leased(ContainerLease),
    NotManaged,
    Full {
        profile: String,
        max: u32,
        active: u32,
    },
}

/// The reserved stack and, when requested, its shared advisory lock. Dropping
/// this value releases the hold explicitly, so a fork-inherited descriptor
/// cannot keep it past the drop. The reservation persists until returned.
#[derive(Debug)]
pub struct ContainerLease {
    state: StateDir,
    /// Boxed so returning a lease by value stays cheap: the record carries the
    /// kept unknown fields of a file a newer Barge may have written.
    record: Box<LeaseRecord>,
    hold: Option<crate::os::LockHold>,
}

impl ContainerLease {
    pub fn id(&self) -> &str {
        &self.record.id
    }

    pub fn profile(&self) -> &str {
        &self.record.profile
    }

    pub fn project(&self) -> &str {
        &self.record.project
    }

    pub fn is_held(&self) -> bool {
        self.hold.is_some()
    }

    /// Release this handle's hold. The reservation remains in the account.
    pub fn release(&mut self) -> Result<()> {
        if let Some(hold) = &self.hold {
            self.record.release_hold(self.state.root(), hold)?;
            self.hold = None;
        }
        Ok(())
    }

    /// Return the reservation to its originating account after stopping the
    /// stack. On failure the handle keeps its hold so the caller can retry.
    pub fn return_lease(&mut self) -> Result<()> {
        return_reservation(&self.state, self.id())?;
        self.hold = None;
        Ok(())
    }
}

/// One recorded lease and the evidence that it has ended, if available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContainerLeaseStatus {
    pub id: String,
    pub profile: String,
    pub project: String,
    pub owner: ContainerOwner,
    pub class: ContainerClass,
    pub ended: Option<ContainerEnding>,
    /// Whether Barge can see the owner. An undetermined owner leaves `ended` empty.
    pub liveness: ContainerLiveness,
    /// Why liveness is undetermined. Present only for [`ContainerLiveness::Undetermined`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undetermined_reason: Option<String>,
    /// Whether a run holds the reservation now. An unreadable hold counts as held.
    pub held: bool,
    /// Changes on every successful renewal, including one that leaves the
    /// lease unchanged otherwise. Compare two reads to see a renewal between them.
    pub revision: u64,
}

/// What Barge can establish about a lease's owner from the checkout and its volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerLiveness {
    /// The owner is present.
    Live,
    /// The owner is confirmed gone.
    Ended,
    /// Barge cannot tell whether the owner is gone. Its reason is recorded
    /// in `undetermined_reason`.
    Undetermined,
}

/// A stack the consumer can tear down, with the volume policy for that teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ContainerEnding {
    pub reason: ContainerEndReason,
    /// Whether the consumer should remove the project's volumes on teardown.
    pub remove_volumes: bool,
}

/// The condition that ended a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerEndReason {
    OwnerEnded,
    HoldReleased,
}

impl Barge {
    /// Reserve a stack, optionally with a hold. A repeat by the same live
    /// owner keeps the original ID and class.
    pub fn container_lease(
        &self,
        request: &ContainerLeaseRequest,
    ) -> Result<ContainerLeaseOutcome> {
        self.container_lease_with_progress(request, &mut || {})
    }

    /// Notify a waiting caller outside the account lock when a profile is full.
    pub(crate) fn container_lease_with_progress(
        &self,
        request: &ContainerLeaseRequest,
        waiting: &mut dyn FnMut(),
    ) -> Result<ContainerLeaseOutcome> {
        if !profiles::read(self.state_dir())?.contains_key(&request.profile) {
            return Ok(ContainerLeaseOutcome::NotManaged);
        }
        self.core.ensure_writable()?;
        validate_name("container project", &request.project)?;
        request.owner.validate()?;

        let mut outcome = {
            let _lock = self.core.state.lock()?;
            self.try_container_lease(request)?
        };
        let started = Instant::now();
        let wait = request.wait.unwrap_or_default();
        while matches!(outcome, ContainerLeaseOutcome::Full { .. }) {
            if started.elapsed() >= wait {
                break;
            }
            waiting();
            let remaining = wait.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(POLL.min(remaining));
            if let Some(_lock) = self.core.state.try_lock()? {
                outcome = self.try_container_lease(request)?;
            }
        }
        Ok(outcome)
    }

    fn try_container_lease(
        &self,
        request: &ContainerLeaseRequest,
    ) -> Result<ContainerLeaseOutcome> {
        let state = self.state_dir();
        let profiles = profiles::read(state)?;
        let Some(&max) = profiles.get(&request.profile) else {
            return Ok(ContainerLeaseOutcome::NotManaged);
        };
        let mut leases = records::all(state)?;
        let key = (request.profile.as_str(), request.project.as_str());
        if let Some(index) = leases.iter().position(|lease| lease.key() == key) {
            return self.repeat_container_lease(request, leases.swap_remove(index));
        }
        match request.owner.state(self, None)? {
            OwnerState::Live => {}
            OwnerState::Ended => return Err(Error::refused("container lease owner has ended")),
            OwnerState::Unknown(reason) => {
                return Err(Error::refused(format!(
                    "container lease owner is unknown: {reason}"
                )))
            }
        }
        let checkout_location = CheckoutLocation::capture(&request.owner)?;
        if request.class == ContainerClass::Worker {
            let workers = leases.iter().filter(|lease| {
                lease.profile == request.profile && lease.class == ContainerClass::Worker
            });
            let active = u32::try_from(workers.count()).unwrap_or(u32::MAX);
            if active >= max {
                return Ok(ContainerLeaseOutcome::Full {
                    profile: request.profile.clone(),
                    max,
                    active,
                });
            }
        }
        let record = LeaseRecord::new(request, checkout_location)?;
        let hold = request.hold.then(|| record.take_hold(state)).transpose()?;
        if let Err(error) = record.write(state) {
            let _ = records::remove(state, &record.id);
            return Err(error);
        }
        Ok(ContainerLeaseOutcome::Leased(ContainerLease {
            state: self.core.state.clone(),
            record: Box::new(record),
            hold,
        }))
    }

    fn repeat_container_lease(
        &self,
        request: &ContainerLeaseRequest,
        record: LeaseRecord,
    ) -> Result<ContainerLeaseOutcome> {
        if record.owner != request.owner {
            return Err(Error::refused(format!(
                "container project {} in profile {} is reserved by lease {}",
                request.project, request.profile, record.id
            )));
        }
        // Once eligible for teardown, a lease must be returned before it can
        // serve a new run. Status uses the same account lock as this check.
        let (liveness, _) = owner_liveness(self, &record);
        if ending(self, &record, liveness).is_some() {
            return Err(Error::refused(format!(
                "container lease {} has ended and needs to be returned",
                record.id
            )));
        }
        let state = self.state_dir();
        // Repeating a lease may promote a held reservation to persistent,
        // but a temporary hold must never demote a persistent reservation.
        // Every successful repeat is recorded, even when nothing else changes,
        // so a release that read the lease earlier can see the renewal.
        let mut record = record;
        record.revision = record.revision.saturating_add(1);
        if record.hold && !request.hold {
            record.hold = false;
        }
        record.write(state)?;
        let hold = request.hold.then(|| record.take_hold(state)).transpose()?;
        Ok(ContainerLeaseOutcome::Leased(ContainerLease {
            state: self.core.state.clone(),
            record: Box::new(record),
            hold,
        }))
    }

    /// Release the reservation after the consumer has stopped the stack.
    /// Repeating a return succeeds.
    pub fn container_return(&self, id: &str) -> Result<()> {
        self.core.ensure_writable()?;
        return_reservation(&self.core.state, id)
    }

    /// Read all reservations. An uncertain owner or hold keeps the lease live
    /// for cleanup purposes.
    pub fn container_status(&self) -> Result<Vec<ContainerLeaseStatus>> {
        let state = self.state_dir();
        // Lease publication creates this directory under the account lock.
        if !records::directory_exists(state)? {
            return Ok(Vec::new());
        }
        let _lock = self.core.state.read_lock()?;
        Ok(records::all(state)?
            .into_iter()
            .map(|record| self.lease_status(record))
            .collect())
    }

    /// Return reservation `id` only if `check` accepts its current status.
    ///
    /// The check and the removal run under the account lock, which every
    /// renewal and hold acquisition also takes. A renewal or hold that lands
    /// first is seen by the check. One that waits finds no reservation and
    /// starts a new one. `check` receives `None` when the reservation is
    /// already gone. It must not call back into this account, or it deadlocks.
    pub fn container_return_if(
        &self,
        id: &str,
        check: impl FnOnce(Option<&ContainerLeaseStatus>) -> Result<()>,
    ) -> Result<()> {
        self.core.ensure_writable()?;
        if !root::valid_id(id) {
            return Err(Error::usage(format!("invalid container lease ID {id:?}")));
        }
        let _lock = self.core.state.lock()?;
        let state = self.state_dir();
        let status = if records::directory_exists(state)? {
            records::all(state)?
                .into_iter()
                .find(|record| record.id == id)
                .map(|record| self.lease_status(record))
        } else {
            None
        };
        check(status.as_ref())?;
        records::remove(state, id)
    }

    /// Status for one recorded lease. The caller holds an account lock.
    fn lease_status(&self, record: LeaseRecord) -> ContainerLeaseStatus {
        let state = self.state_dir();
        let (liveness, undetermined_reason) = owner_liveness(self, &record);
        let ended = ending(self, &record, liveness);
        let held = record.hold && record.is_held(state).unwrap_or(true);
        ContainerLeaseStatus {
            id: record.id,
            profile: record.profile,
            project: record.project,
            owner: record.owner,
            class: record.class,
            ended,
            liveness,
            undetermined_reason,
            held,
            revision: record.revision,
        }
    }
}

fn return_reservation(state: &StateDir, id: &str) -> Result<()> {
    if !root::valid_id(id) {
        return Err(Error::usage(format!("invalid container lease ID {id:?}")));
    }
    let _lock = state.lock()?;
    records::remove(state.root(), id)
}

/// Owner liveness and, when it is undetermined, the reason. An inspection
/// error is undetermined too, so it keeps the reservation.
fn owner_liveness(barge: &Barge, record: &LeaseRecord) -> (ContainerLiveness, Option<String>) {
    match record.owner.state(barge, record.checkout_location.as_ref()) {
        Ok(OwnerState::Live) => (ContainerLiveness::Live, None),
        Ok(OwnerState::Ended) => (ContainerLiveness::Ended, None),
        Ok(OwnerState::Unknown(reason)) => {
            (ContainerLiveness::Undetermined, Some(reason.to_owned()))
        }
        Err(error) => (ContainerLiveness::Undetermined, Some(error.to_string())),
    }
}

fn ending(
    barge: &Barge,
    record: &LeaseRecord,
    liveness: ContainerLiveness,
) -> Option<ContainerEnding> {
    match liveness {
        ContainerLiveness::Ended => {
            return Some(ContainerEnding {
                reason: ContainerEndReason::OwnerEnded,
                remove_volumes: true,
            })
        }
        // Barge cannot prove the owner is gone, so the lease stays reserved.
        ContainerLiveness::Undetermined => return None,
        ContainerLiveness::Live => {}
    }
    // An unreadable hold check keeps the reservation.
    if record.class == ContainerClass::Worker
        && record.hold
        && !record.is_held(barge.state_dir()).ok()?
    {
        return Some(ContainerEnding {
            reason: ContainerEndReason::HoldReleased,
            remove_volumes: false,
        });
    }
    None
}
