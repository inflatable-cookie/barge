//! Container lease acquisition with wait slices, ended-lease renewal, and
//! bounded sweep retries when a profile is at worker capacity.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use barge::container::{
    ContainerClass, ContainerEndReason, ContainerLease, ContainerLeaseOutcome,
    ContainerLeaseRequest, ContainerLeaseStatus, ContainerOwner,
};
use barge::Barge;
use serde::Serialize;

use super::lock::SweepLockMode;
use super::runtime::LeaseRuntime;
use super::sweep::{
    end_reason_label, sweep_profile_leases_with_mode, SweepMode, SweepOptions, SweepReport,
};
use super::{find_lease, return_lease_by_id, LeaseError};

/// Default wait budget when waiting for a free worker slot (300 seconds).
pub const DEFAULT_LEASE_WAIT: Duration = Duration::from_secs(300);

/// Default duration of each wait slice between sweep passes (2 seconds).
pub const DEFAULT_LEASE_WAIT_SLICE: Duration = Duration::from_secs(2);

/// Options controlling lease acquisition wait budgets, sweep slices, and locking.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseAcquireOptions {
    /// Maximum total time to wait for a free worker slot.
    pub wait_budget: Duration,
    /// Duration of each inner wait slice before attempting another sweep.
    pub wait_slice: Duration,
    /// Optional override for the per-profile advisory sweep lock directory.
    pub lock_dir: Option<PathBuf>,
}

impl Default for LeaseAcquireOptions {
    fn default() -> Self {
        Self {
            wait_budget: DEFAULT_LEASE_WAIT,
            wait_slice: DEFAULT_LEASE_WAIT_SLICE,
            lock_dir: None,
        }
    }
}

impl LeaseAcquireOptions {
    /// Create acquisition options with explicit wait budget and slice durations.
    pub fn new(wait_budget: Duration, wait_slice: Duration) -> Self {
        Self {
            wait_budget,
            wait_slice,
            lock_dir: None,
        }
    }

    /// Override the per-profile advisory sweep lock directory.
    #[must_use]
    pub fn with_lock_dir(mut self, lock_dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(lock_dir.into());
        self
    }

    fn sweep_options(&self) -> SweepOptions {
        match &self.lock_dir {
            Some(dir) => SweepOptions::new().with_lock_dir(dir.clone()),
            None => SweepOptions::new(),
        }
    }
}

/// Result of attempting to acquire a Barge container lease.
#[derive(Debug)]
#[must_use]
#[non_exhaustive]
pub enum LeaseAcquireOutcome {
    /// A Barge lease was reserved (and held if requested).
    Leased(ContainerLease),
    /// Barge is absent or does not manage this profile; proceed unmanaged.
    NotManaged,
}

/// One worker lease currently occupying a slot on a full profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct WorkerSlotHolder {
    /// Compose or stack project name.
    pub project: String,
    /// Resolved worktree path, checkout path, or fallback worktree identifier.
    pub owner: String,
    /// Reason the lease has ended, if it is still awaiting cleanup.
    pub ended_reason: Option<ContainerEndReason>,
}

impl fmt::Display for WorkerSlotHolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ended_reason {
            Some(reason) => write!(
                f,
                "{} ({}, ended: {})",
                self.project,
                self.owner,
                end_reason_label(reason)
            ),
            None => write!(f, "{} ({})", self.project, self.owner),
        }
    }
}

/// Snapshot emitted once when a caller begins waiting for a full profile.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeaseWaitNotice {
    /// Runtime profile name.
    pub profile: String,
    /// Active worker slots currently occupied.
    pub active: u32,
    /// Maximum worker slots configured for the profile.
    pub max: u32,
    /// Total wait budget for this acquisition.
    pub wait_budget: Duration,
    /// Worker slot holders observed when waiting began.
    pub holders: Vec<WorkerSlotHolder>,
}

impl fmt::Display for LeaseWaitNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.holders.is_empty() {
            return write!(
                f,
                "waiting up to {}s for a container slot on profile `{}` ({}/{} in use)",
                self.wait_budget.as_secs(),
                self.profile,
                self.active,
                self.max
            );
        }
        let summary: Vec<String> = self.holders.iter().map(ToString::to_string).collect();
        write!(
            f,
            "waiting up to {}s for a container slot on profile `{}` ({}/{} in use: {})",
            self.wait_budget.as_secs(),
            self.profile,
            self.active,
            self.max,
            summary.join(", "),
        )
    }
}

/// Structured error payload returned when a profile remains full after the wait
/// budget is exhausted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LeasePoolFull {
    /// Runtime profile name.
    pub profile: String,
    /// Active worker slots currently occupied.
    pub active: u32,
    /// Maximum worker slots configured for the profile.
    pub max: u32,
    /// Total wait budget that was exhausted.
    pub wait_budget: Duration,
    /// Deterministic, project-sorted list of active worker slot holders.
    pub holders: Vec<WorkerSlotHolder>,
    /// Sweep failure diagnostics collected during the wait.
    pub sweep_notes: Vec<String>,
}

impl fmt::Display for LeasePoolFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "container lease pool for profile `{}` is full ({}/{} active worker slots) after waiting {}s",
            self.profile,
            self.active,
            self.max,
            self.wait_budget.as_secs(),
        )?;
        if !self.holders.is_empty() {
            f.write_str("\nactive holders:")?;
            for holder in &self.holders {
                write!(f, "\n  - {holder}")?;
            }
        }
        if !self.sweep_notes.is_empty() {
            write!(
                f,
                "\nsweep failures during wait: {}",
                self.sweep_notes.join("; ")
            )?;
        }
        Ok(())
    }
}

/// Acquire a Barge container lease, sweeping ended and orphaned stacks before
/// and between wait slices when the profile is at capacity.
///
/// # Errors
///
/// Returns [`LeaseError::Full`] with active holder details when the wait budget
/// is exhausted, or [`LeaseError::Barge`] / [`LeaseError::Io`] on account or
/// lock errors.
pub fn acquire_container_lease(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    request: &ContainerLeaseRequest,
    options: &LeaseAcquireOptions,
) -> Result<LeaseAcquireOutcome, LeaseError> {
    acquire_container_lease_with_notice(barge, runtime, request, options, &mut |_| {})
}

/// Acquire a Barge container lease, invoking `on_wait` once if the caller must
/// wait for a full profile.
///
/// # Errors
///
/// Returns [`LeaseError::Full`] with active holder details when the wait budget
/// is exhausted, or [`LeaseError::Barge`] / [`LeaseError::Io`] on account or
/// lock errors.
pub fn acquire_container_lease_with_notice(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    request: &ContainerLeaseRequest,
    options: &LeaseAcquireOptions,
    on_wait: &mut dyn FnMut(&LeaseWaitNotice),
) -> Result<LeaseAcquireOutcome, LeaseError> {
    acquire_with(
        barge,
        runtime,
        request,
        options,
        on_wait,
        Instant::now,
        Barge::container_lease,
    )
}

pub(super) fn acquire_with(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    request: &ContainerLeaseRequest,
    options: &LeaseAcquireOptions,
    on_wait: &mut dyn FnMut(&LeaseWaitNotice),
    now: impl Fn() -> Instant,
    mut reserve: impl FnMut(&Barge, &ContainerLeaseRequest) -> barge::Result<ContainerLeaseOutcome>,
) -> Result<LeaseAcquireOutcome, LeaseError> {
    let Some(barge) = barge else {
        return Ok(LeaseAcquireOutcome::NotManaged);
    };
    if !barge.state_dir().join("container-profiles.json").exists() {
        return Ok(LeaseAcquireOutcome::NotManaged);
    }

    let sweep_options = options.sweep_options();
    if let Some(renewed) = renew_released_lease(barge, request, &sweep_options)? {
        return Ok(renewed);
    }
    let mut announced_wait = false;
    let mut attempted_full_sweep = false;
    let mut last_sweep_notes = Vec::new();
    record_try_sweep_notes(
        sweep_profile_leases_with_mode(
            Some(barge),
            runtime,
            &request.profile,
            SweepMode::EndedOnly,
            SweepLockMode::TryLock,
            &sweep_options,
        ),
        &mut last_sweep_notes,
    );

    let started = now();
    loop {
        let remaining = options
            .wait_budget
            .saturating_sub(now().saturating_duration_since(started));
        let mut attempt = request.clone();
        attempt.wait = (!remaining.is_zero()).then(|| options.wait_slice.min(remaining));

        match reserve(barge, &attempt)? {
            ContainerLeaseOutcome::Leased(lease) => {
                return Ok(LeaseAcquireOutcome::Leased(lease));
            }
            ContainerLeaseOutcome::NotManaged => {
                return Ok(LeaseAcquireOutcome::NotManaged);
            }
            ContainerLeaseOutcome::Full {
                profile,
                max,
                active,
            } => {
                let budget_exhausted =
                    now().saturating_duration_since(started) >= options.wait_budget;
                if !budget_exhausted && !announced_wait {
                    announced_wait = true;
                    let notice = LeaseWaitNotice {
                        profile: profile.clone(),
                        active,
                        max,
                        wait_budget: options.wait_budget,
                        holders: resolve_worker_slot_holders(barge, &profile),
                    };
                    on_wait(&notice);
                }
                let mode = if attempted_full_sweep {
                    SweepMode::EndedOnly
                } else {
                    attempted_full_sweep = true;
                    SweepMode::Full
                };
                let sweep_result = sweep_profile_leases_with_mode(
                    Some(barge),
                    runtime,
                    &request.profile,
                    mode,
                    SweepLockMode::TryLock,
                    &sweep_options,
                );
                let reclaimed = sweep_result_reclaimed(&sweep_result);
                record_try_sweep_notes(sweep_result, &mut last_sweep_notes);

                if !budget_exhausted {
                    continue;
                }
                if reclaimed {
                    let mut retry = request.clone();
                    retry.wait = None;
                    match reserve(barge, &retry)? {
                        ContainerLeaseOutcome::Leased(lease) => {
                            return Ok(LeaseAcquireOutcome::Leased(lease));
                        }
                        ContainerLeaseOutcome::NotManaged => {
                            return Ok(LeaseAcquireOutcome::NotManaged);
                        }
                        ContainerLeaseOutcome::Full {
                            profile,
                            max,
                            active,
                        } => {
                            return Err(LeaseError::Full(build_pool_full(
                                barge,
                                profile,
                                active,
                                max,
                                options.wait_budget,
                                last_sweep_notes,
                            )));
                        }
                    }
                }
                return Err(LeaseError::Full(build_pool_full(
                    barge,
                    profile,
                    active,
                    max,
                    options.wait_budget,
                    last_sweep_notes,
                )));
            }
        }
    }
}

/// Return and retake `(profile, project)` when its own owner comes back after
/// the hold ended, coordinated under the per-profile sweep lock so a concurrent
/// sweeper or release cannot tear the stack down mid-renewal.
pub(super) fn renew_released_lease(
    barge: &Barge,
    request: &ContainerLeaseRequest,
    sweep_options: &super::SweepOptions,
) -> Result<Option<LeaseAcquireOutcome>, LeaseError> {
    let initial = find_lease(barge, &request.profile, &request.project)?.filter(|lease| {
        lease.owner == request.owner
            && lease
                .ended
                .is_some_and(|ending| ending.reason == ContainerEndReason::HoldReleased)
    });
    if initial.is_none() {
        return Ok(None);
    }
    let lock_dir = sweep_options
        .lock_dir
        .clone()
        .unwrap_or_else(|| super::default_sweep_lock_dir(barge.state_dir()));
    let _guard =
        super::acquire_profile_sweep_lock(&lock_dir, &request.profile, SweepLockMode::Blocking)?;

    let released = find_lease(barge, &request.profile, &request.project)?.filter(|lease| {
        lease.owner == request.owner
            && lease
                .ended
                .is_some_and(|ending| ending.reason == ContainerEndReason::HoldReleased)
    });
    let Some(released) = released else {
        return Ok(None);
    };
    return_lease_by_id(Some(barge), &released.id)?;
    let mut attempt = request.clone();
    attempt.wait = None;
    Ok(match barge.container_lease(&attempt)? {
        ContainerLeaseOutcome::Leased(lease) => Some(LeaseAcquireOutcome::Leased(lease)),
        ContainerLeaseOutcome::NotManaged => Some(LeaseAcquireOutcome::NotManaged),
        ContainerLeaseOutcome::Full { .. } => None,
    })
}

/// List worker leases currently occupying slots on `profile`, sorted
/// deterministically by project and lease ID.
///
/// Best-effort diagnostic helper: unreadable Barge state returns an empty list
/// so it never masks a [`LeaseError::Full`] error.
pub fn resolve_worker_slot_holders(barge: &Barge, profile: &str) -> Vec<WorkerSlotHolder> {
    let Ok(statuses) = barge.container_status() else {
        return Vec::new();
    };
    let mut worker_leases: Vec<ContainerLeaseStatus> = statuses
        .into_iter()
        .filter(|lease| lease.profile == profile && lease.class == ContainerClass::Worker)
        .collect();
    worker_leases.sort_by(|left, right| {
        left.project
            .cmp(&right.project)
            .then_with(|| left.id.cmp(&right.id))
    });
    worker_leases
        .into_iter()
        .map(|lease| WorkerSlotHolder {
            owner: describe_container_owner(barge, &lease.owner),
            ended_reason: lease.ended.map(|ending| ending.reason),
            project: lease.project,
        })
        .collect()
}

/// Human-readable description of a [`ContainerOwner`].
pub fn describe_container_owner(_barge: &Barge, owner: &ContainerOwner) -> String {
    match owner {
        ContainerOwner::Worktree(worktree_id) => format!("worktree:{worktree_id}"),
        ContainerOwner::Checkout(path) => path.display().to_string(),
    }
}

fn build_pool_full(
    barge: &Barge,
    profile: String,
    active: u32,
    max: u32,
    wait_budget: Duration,
    sweep_notes: Vec<String>,
) -> LeasePoolFull {
    let holders = resolve_worker_slot_holders(barge, &profile);
    LeasePoolFull {
        profile,
        active,
        max,
        wait_budget,
        holders,
        sweep_notes,
    }
}

fn sweep_result_reclaimed(result: &Result<Option<SweepReport>, LeaseError>) -> bool {
    matches!(result, Ok(Some(report)) if !report.returned_leases.is_empty())
}

fn record_try_sweep_notes(
    result: Result<Option<SweepReport>, LeaseError>,
    last_notes: &mut Vec<String>,
) {
    match result {
        // Contended lock skipped this slice; keep notes from the last sweep that ran.
        Ok(None) => {}
        Ok(Some(report)) => collect_sweep_notes(Ok(report), last_notes),
        Err(error) => collect_sweep_notes(Err(error), last_notes),
    }
}

fn collect_sweep_notes(result: Result<SweepReport, LeaseError>, last_notes: &mut Vec<String>) {
    last_notes.clear();
    match result {
        Ok(report) => {
            for failure in report.retained_failures {
                let target = if failure.project.is_empty() {
                    failure.profile
                } else {
                    format!("{}/{}", failure.profile, failure.project)
                };
                last_notes.push(format!("{target}: {}", failure.error));
            }
        }
        Err(error) => last_notes.push(error.to_string()),
    }
}
