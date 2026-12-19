//! Account-scoped leases on remote machine slots. Consumers stop work before
//! returning a slot.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::machine_state::{self, HoldRecord, LeaseRecord, MachineState, SlotRecord, Unavailable};
use super::placement::{self, CandidateNote, RemoteLiveState, RemoteStateProbe};
use super::targets::{validate_machine, Targets};
use super::wait::{Queue, Waiter};
use super::{DenyReason, Platform, RunOwner, RunRequest, Waiting};
use crate::lease_owner::{CheckoutLocation, OwnerState};
use crate::{root, Barge, Error, Result};

const POLL: Duration = Duration::from_millis(20);

pub(super) struct RemotePreviewOutcome<'a> {
    pub(super) machine: std::result::Result<(&'a str, String), Unavailable>,
    pub(super) candidates: Vec<CandidateNote>,
}

pub(super) struct RemoteResolveOutcome {
    pub(super) lease: std::result::Result<(MachineLease, String), Unavailable>,
    pub(super) candidates: Vec<CandidateNote>,
}

enum TryLease {
    Done(RemoteResolveOutcome),
    /// One or more matching remotes became free or unheld after the last
    /// unlocked sample and must be probed outside the account lock before
    /// evaluating or leasing them.
    NeedProbe(Vec<String>),
}

/// One reserved remote slot. Dropping the lease releases its cooperative
/// hold explicitly, so a descriptor a fork inherited cannot keep the slot
/// reserved past the drop.
#[derive(Debug)]
#[must_use]
pub struct MachineLease {
    id: String,
    machine: String,
    slot: u32,
    platform: Platform,
    state_dir: PathBuf,
    _hold: crate::os::LockHold,
}

impl MachineLease {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn machine(&self) -> &str {
        &self.machine
    }

    pub fn slot(&self) -> u32 {
        self.slot
    }

    /// The target platform declared when this lease was reserved.
    pub fn platform(&self) -> &Platform {
        &self.platform
    }

    /// The account that owns the lease and its machine registry.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Every live handle carries a hold.
    pub fn is_held(&self) -> bool {
        true
    }
}

/// Local account reservations and operator holds.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct MachineStatus {
    pub leases: Vec<MachineLeaseStatus>,
    pub holds: Vec<MachineHold>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineLeaseStatus {
    pub id: String,
    pub machine: String,
    pub slot: u32,
    pub repo: String,
    pub owner: RunOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub ended: Option<MachineEndReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineEndReason {
    OwnerEnded,
    HoldReleased,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineHold {
    pub machine: String,
    pub reason: Option<String>,
}

impl Barge {
    /// Stop taking new leases on this machine. Existing leases can finish.
    pub fn machine_hold(&self, machine: &str, reason: Option<String>) -> Result<()> {
        validate_machine(machine)?;
        self.core.ensure_writable()?;
        let _lock = self.core.state.lock()?;
        let state = self.state_dir();
        let mut records = MachineState::read(state)?;
        let record = records.machines.entry(machine.to_owned()).or_default();
        let extra = record
            .hold
            .take()
            .map(|hold| hold.extra)
            .unwrap_or_default();
        record.hold = Some(HoldRecord { reason, extra });
        records.write(state)
    }

    /// Allow new leases on this machine. Releasing an absent hold succeeds.
    pub fn machine_release(&self, machine: &str) -> Result<()> {
        self.machine_release_many(&[machine])
    }

    /// Clear the operator holds for several keys in one state update.
    pub fn machine_release_many(&self, machines: &[&str]) -> Result<()> {
        for machine in machines {
            validate_machine(machine)?;
        }
        self.core.ensure_writable()?;
        let _lock = self.core.state.lock()?;
        let state = self.state_dir();
        let mut records = MachineState::read(state)?;
        let mut changed = false;
        for machine in machines {
            if let Some(record) = records.machines.get_mut(*machine) {
                if record.hold.take().is_some() {
                    changed = true;
                    // An empty record is cleaned up, unless it still carries a
                    // field a newer Barge wrote: that record is data to keep.
                    if record.slots.is_empty() && record.extra.is_empty() {
                        records.machines.remove(*machine);
                    }
                }
            }
        }
        if changed {
            records.write(state)?;
        }
        Ok(())
    }

    /// Return the slot after the consumer has stopped its work. Repeating a
    /// return succeeds. The last repository is kept for warm placement.
    pub fn machine_return(&self, id: &str) -> Result<()> {
        self.core.ensure_writable()?;
        if !root::valid_id(id) {
            return Err(Error::usage(format!("invalid machine lease ID {id:?}")));
        }
        let _lock = self.core.state.lock()?;
        let state = self.state_dir();
        let mut records = MachineState::read(state)?;
        if records
            .host_display
            .as_ref()
            .and_then(|slot| slot.lease.as_ref())
            .is_some_and(|lease| lease.id == id)
        {
            records.host_display = None;
            records.write(state)?;
            machine_state::remove_hold(state, id);
            return Ok(());
        }
        let slot = records
            .machines
            .values_mut()
            .flat_map(|machine| machine.slots.values_mut())
            .find(|slot| slot.lease.as_ref().is_some_and(|lease| lease.id == id));
        if let Some(slot) = slot {
            slot.lease = None;
            records.write(state)?;
        }
        machine_state::remove_hold(state, id);
        Ok(())
    }

    /// Read reservations with their endings, plus operator holds. Uncertain
    /// liveness leaves the reservation in place.
    pub fn machine_status(&self) -> Result<MachineStatus> {
        let state = self.state_dir();
        if !MachineState::exists(state)? {
            return Ok(MachineStatus::default());
        }
        let _lock = self.core.state.read_lock()?;
        let mut status = MachineStatus::default();
        let records = MachineState::read(state)?;
        if let Some(super::machine_state::SlotRecord {
            repo,
            lease: Some(lease),
            ..
        }) = records.host_display
        {
            let ended = ending(self, &lease);
            status.leases.push(MachineLeaseStatus {
                id: lease.id,
                machine: "host display".to_owned(),
                slot: 0,
                repo,
                owner: lease.owner,
                cwd: lease.cwd,
                ended,
            });
        }
        for (machine, record) in records.machines {
            if let Some(hold) = record.hold {
                status.holds.push(MachineHold {
                    machine: machine.clone(),
                    reason: hold.reason,
                });
            }
            for (slot, record) in record.slots {
                if let Some(lease) = record.lease {
                    let ended = ending(self, &lease);
                    status.leases.push(MachineLeaseStatus {
                        id: lease.id,
                        machine: machine.clone(),
                        slot,
                        repo: record.repo,
                        owner: lease.owner,
                        cwd: lease.cwd,
                        ended,
                    });
                }
            }
        }
        Ok(status)
    }

    pub(super) fn preview_remote<'a>(
        &self,
        request: &'a RunRequest,
        targets: &'a Targets,
        probe: &dyn RemoteStateProbe,
    ) -> Result<RemotePreviewOutcome<'a>> {
        let mut matching = targets.matching_remote(request).peekable();
        if matching.peek().is_none() {
            return Ok(RemotePreviewOutcome {
                machine: Err(Unavailable::NoMatch),
                candidates: targets.unmatched_remote_candidates(request),
            });
        }
        let has_cwd = super::validate_cwd(request.cwd.as_deref())?.is_some();
        let mut records = MachineState::read(self.state_dir())?;
        reclaim_ended(self, &mut records);
        let to_probe =
            placement::machines_to_probe(&records, targets.matching_remote(request), request);
        let live_states = placement::sample_remotes(&to_probe, probe);
        let eval = placement::evaluate_remotes(&records, matching, request, has_cwd, &live_states);
        let machine = match eval.selected {
            Some(selected) => {
                let why = placement::explain_remote(&selected);
                Ok((selected.target.machine.as_str(), why))
            }
            None => Err(eval.unavailable),
        };
        let mut candidates = eval.candidates;
        candidates.extend(targets.unmatched_remote_candidates(request));
        Ok(RemotePreviewOutcome {
            machine,
            candidates,
        })
    }

    /// Sample live remote state outside the account lock so slow or unreachable
    /// machines never block unrelated Barge state operations or lease returns.
    fn sample_remote_states(
        &self,
        request: &RunRequest,
        probe: &dyn RemoteStateProbe,
    ) -> Result<BTreeMap<String, RemoteLiveState>> {
        let state = self.state_dir();
        let targets = Targets::read(state)?;
        let mut records = MachineState::read(state)?;
        reclaim_ended(self, &mut records);
        let to_probe =
            placement::machines_to_probe(&records, targets.matching_remote(request), request);
        Ok(placement::sample_remotes(&to_probe, probe))
    }

    /// Sample live state outside the account lock, then lock and lease. If a
    /// remote became free or unheld while probing, release the lock, probe the
    /// newly eligible remote(s), and retry before selecting.
    fn sample_and_try_lease(
        &self,
        request: &RunRequest,
        targets: &mut Targets,
        probe: &dyn RemoteStateProbe,
        blocking_lock: bool,
    ) -> Result<Option<RemoteResolveOutcome>> {
        let mut live_states = self.sample_remote_states(request, probe)?;
        loop {
            let attempt = if blocking_lock {
                let _lock = self.core.state.lock()?;
                self.try_machine_lease(request, targets, &live_states)?
            } else {
                let Some(_lock) = self.core.state.try_lock()? else {
                    return Ok(None);
                };
                self.try_machine_lease(request, targets, &live_states)?
            };
            match attempt {
                TryLease::Done(outcome) => return Ok(Some(outcome)),
                TryLease::NeedProbe(missing) => {
                    for machine in missing {
                        live_states.insert(machine.clone(), probe.probe(&machine));
                    }
                }
            }
        }
    }

    pub(super) fn resolve_remote(
        &self,
        request: &RunRequest,
        targets: &mut Targets,
        wait: Duration,
        progress: &mut dyn FnMut(Waiting),
        probe: &dyn RemoteStateProbe,
        host_fallback_on_clear: bool,
    ) -> Result<(RemoteResolveOutcome, Duration)> {
        if targets.matching_remote(request).next().is_none() {
            return Ok((
                RemoteResolveOutcome {
                    lease: Err(Unavailable::NoMatch),
                    candidates: targets.unmatched_remote_candidates(request),
                },
                Duration::ZERO,
            ));
        }

        self.core.ensure_writable()?;
        let started = Instant::now();
        let Some(mut outcome) = self.sample_and_try_lease(request, targets, probe, true)? else {
            return Ok((
                RemoteResolveOutcome {
                    lease: Err(Unavailable::NoMatch),
                    candidates: targets.unmatched_remote_candidates(request),
                },
                started.elapsed(),
            ));
        };
        let mut waiter = None;
        while matches!(
            outcome.lease,
            Err(Unavailable::Full { .. } | Unavailable::Filtered { .. })
        ) {
            if started.elapsed() >= wait {
                break;
            }
            if host_fallback_on_clear && !self.core.os.host_load().is_critical() {
                break;
            }
            if let Err(Unavailable::Full { machine }) = &outcome.lease {
                Waiter::report(
                    &mut waiter,
                    self.state_dir(),
                    Queue::Machine,
                    machine,
                    progress,
                );
            }
            let remaining = wait.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(POLL.min(remaining));
            if let Some(next) = self.sample_and_try_lease(request, targets, probe, false)? {
                outcome = next;
            }
        }
        outcome
            .candidates
            .extend(targets.unmatched_remote_candidates(request));
        Ok((outcome, started.elapsed()))
    }

    // The caller holds the account lock across selection and publication.
    // All remote live-state probes happen outside this lock in `sample_and_try_lease`.
    fn try_machine_lease(
        &self,
        request: &RunRequest,
        targets: &mut Targets,
        live_states: &BTreeMap<String, RemoteLiveState>,
    ) -> Result<TryLease> {
        let cwd = super::validate_cwd(request.cwd.as_deref())?;
        let has_cwd = cwd.is_some();
        let state = self.state_dir();
        *targets = Targets::read(state)?;
        let mut records = MachineState::read(state)?;
        persist_reclaimed(self, &mut records)?;
        let missing: Vec<String> =
            placement::machines_to_probe(&records, targets.matching_remote(request), request)
                .into_iter()
                .filter(|machine| !live_states.contains_key(machine))
                .collect();
        if !missing.is_empty() {
            return Ok(TryLease::NeedProbe(missing));
        }
        let eval = placement::evaluate_remotes(
            &records,
            targets.matching_remote(request),
            request,
            has_cwd,
            live_states,
        );
        let Some(selected) = eval.selected else {
            return Ok(TryLease::Done(RemoteResolveOutcome {
                lease: Err(eval.unavailable),
                candidates: eval.candidates,
            }));
        };
        let why = placement::explain_remote(&selected);
        let target = selected.target;
        let slot = selected.slot;
        let machine = &target.machine;
        request.owner.validate()?;
        match request.owner.state(self, None)? {
            OwnerState::Live => {}
            OwnerState::Ended => return Err(Error::refused("machine lease owner has ended")),
            OwnerState::Unknown(_) => return Err(Error::refused("machine lease owner is unknown")),
        }
        let lease = LeaseRecord {
            id: root::mint_id()?,
            owner: request.owner.clone(),
            checkout_location: CheckoutLocation::capture(&request.owner)?,
            display: request.needs.display,
            cwd,
            extra: crate::Extra::new(),
        };
        let hold = lease.take_hold(state)?;
        let id = lease.id.clone();
        let record = records.machines.entry(machine.to_owned()).or_default();
        let extra = record
            .slots
            .get(&slot)
            .map(|previous| previous.extra.clone())
            .unwrap_or_default();
        record.slots.insert(
            slot,
            SlotRecord {
                repo: request.source.repo.clone(),
                lease: Some(lease),
                extra,
            },
        );
        if let Err(error) = records.write(state) {
            machine_state::remove_hold(state, &id);
            return Err(error);
        }
        Ok(TryLease::Done(RemoteResolveOutcome {
            lease: Ok((
                MachineLease {
                    id,
                    machine: machine.to_owned(),
                    slot,
                    platform: target.platform.clone(),
                    state_dir: state.to_owned(),
                    _hold: hold,
                },
                why,
            )),
            candidates: eval.candidates,
        }))
    }
}

impl Unavailable {
    pub(super) fn denial(&self) -> Option<DenyReason> {
        match self {
            Self::Full { .. } => Some(DenyReason::MachinesFull),
            Self::Filtered { detail } => Some(DenyReason::MachinesFiltered {
                detail: detail.clone(),
            }),
            Self::Held => Some(DenyReason::MachinesHeld),
            Self::NoMatch => None,
        }
    }
}

fn ending(barge: &Barge, lease: &LeaseRecord) -> Option<MachineEndReason> {
    match lease
        .owner
        .state(barge, lease.checkout_location.as_ref())
        .ok()?
    {
        OwnerState::Ended => Some(MachineEndReason::OwnerEnded),
        OwnerState::Unknown(_) => None,
        OwnerState::Live if !lease.is_held(barge.state_dir()).ok()? => {
            Some(MachineEndReason::HoldReleased)
        }
        OwnerState::Live => None,
    }
}

// Preview applies the same eligibility rules in memory without changing state.
pub(super) fn reclaim_ended(barge: &Barge, records: &mut MachineState) -> Vec<String> {
    let mut removed = Vec::new();
    if records
        .host_display
        .as_ref()
        .and_then(|slot| slot.lease.as_ref())
        .is_some_and(|lease| reclaimable(barge, lease))
    {
        if let Some(slot) = records.host_display.take() {
            if let Some(lease) = slot.lease {
                removed.push(lease.id);
            }
        }
    }
    for slot in records
        .machines
        .values_mut()
        .flat_map(|machine| machine.slots.values_mut())
    {
        if slot
            .lease
            .as_ref()
            .is_some_and(|lease| reclaimable(barge, lease))
        {
            if let Some(lease) = slot.lease.take() {
                removed.push(lease.id);
            }
        }
    }
    removed
}

fn reclaimable(barge: &Barge, lease: &LeaseRecord) -> bool {
    matches!(lease.is_held(barge.state_dir()), Ok(false)) && ending(barge, lease).is_some()
}

// Caller holds the state write lock. Publish first so a failed write keeps its hold.
pub(super) fn persist_reclaimed(barge: &Barge, records: &mut MachineState) -> Result<()> {
    let removed = reclaim_ended(barge, records);
    if !removed.is_empty() {
        records.write(barge.state_dir())?;
        for id in removed {
            machine_state::remove_hold(barge.state_dir(), &id);
        }
    }
    Ok(())
}
