//! Ended-lease reclaim and orphaned `barge.lease` container sweeps.
//!
//! Preserves two safety invariants:
//! - Dead/ended leases on running profiles are torn down with the volume policy
//!   from [`ContainerEnding`] before being returned to Barge; leases on stopped
//!   profiles are recorded without tearing down or returning them.
//! - Foreign-lease safety: a container stack whose `barge.lease` label names a
//!   live lease, or whose `(profile, project)` is held by any live or retained
//!   lease, is never torn down as an orphan. Unreadable Barge state fails closed.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use barge::container::{ContainerEndReason, ContainerEnding, ContainerLeaseStatus, ContainerOwner};
use barge::Barge;
use serde::Serialize;

use super::lock::{acquire_profile_sweep_lock, resolve_lock_dir, SweepLockMode};
use super::runtime::{LeaseRuntime, ObservedContainer};
use super::LeaseError;

/// Scope of a per-profile container lease sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SweepMode {
    /// Reclaim ended leases only; skip runtime discovery when none are ended
    /// and never scan `list_containers` for orphans.
    EndedOnly,
    /// Reclaim ended leases and scan `list_containers` for orphaned
    /// `barge.lease`-labelled stacks.
    Full,
}

/// Configuration for ended-lease and orphan sweeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SweepOptions {
    /// Optional override for the per-profile advisory sweep lock directory.
    ///
    /// When `None`, locks live under `<barge.state_dir()>/container-sweep-locks/`.
    pub lock_dir: Option<PathBuf>,
}

impl SweepOptions {
    /// Create default sweep options using Barge's own sweep lock directory.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the per-profile advisory sweep lock directory.
    #[must_use]
    pub fn with_lock_dir(mut self, lock_dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(lock_dir.into());
        self
    }
}

/// Category of a retained failure recorded during a sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SweepFailureKind {
    /// Tearing down or returning an ended lease failed, or its profile was stopped.
    EndedLease,
    /// Listing containers on a running profile failed.
    ProfileInventory,
    /// Tearing down an orphaned `barge.lease` stack failed or lacked a project label.
    OrphanContainer,
}

/// One ended Barge lease torn down and returned during a sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SweptLease {
    /// Returned lease ID.
    pub id: String,
    /// Runtime profile name.
    pub profile: String,
    /// Compose or stack project name.
    pub project: String,
    /// Reason the lease ended.
    pub reason: ContainerEndReason,
    /// Whether volumes were removed during teardown.
    pub remove_volumes: bool,
    /// Number of runtime resources removed.
    pub removed_count: usize,
}

/// One orphaned `barge.lease`-labelled stack torn down during a sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SweptOrphan {
    /// Orphaned `barge.lease` label value.
    pub lease_id: String,
    /// Runtime profile name.
    pub profile: String,
    /// Compose or stack project name.
    pub project: String,
    /// Names of containers in the torn-down stack.
    pub containers: Vec<String>,
    /// Whether volumes were removed during teardown.
    pub remove_volumes: bool,
    /// Number of runtime resources removed.
    pub removed_count: usize,
}

/// One orphaned `barge.lease`-labelled stack skipped because another lease
/// currently holds `(profile, project)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SkippedOrphan {
    /// Stale `barge.lease` label value on the skipped container(s).
    pub lease_id: String,
    /// Live or retained lease ID currently holding `(profile, project)`.
    pub held_by_lease_id: String,
    /// Runtime profile name.
    pub profile: String,
    /// Compose or stack project name.
    pub project: String,
    /// Names of containers in the skipped stack.
    pub containers: Vec<String>,
    /// Human-readable explanation of why teardown was skipped.
    pub reason: String,
}

/// One lease, orphan, or profile inventory step that did not complete cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SweepFailure {
    /// Lease ID if associated with a lease or orphan, else empty.
    pub lease_id: String,
    /// Runtime profile name.
    pub profile: String,
    /// Project or container name if known, else empty.
    pub project: String,
    /// Failure category.
    pub kind: SweepFailureKind,
    /// Human-readable error message.
    pub error: String,
}

/// Aggregate report returned by ended-lease and orphan sweeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SweepReport {
    /// Whether a Barge account was present to manage leases.
    pub barge_managed: bool,
    /// Running profiles swept during this pass.
    pub profiles_swept: Vec<String>,
    /// Profiles observed as stopped.
    pub stopped_profiles: Vec<String>,
    /// Ended leases torn down and returned to Barge.
    pub returned_leases: Vec<SweptLease>,
    /// Orphaned `barge.lease` stacks torn down.
    pub orphans_torn_down: Vec<SweptOrphan>,
    /// Orphaned `barge.lease` stacks skipped due to a live or retained holder.
    pub skipped_orphans: Vec<SkippedOrphan>,
    /// Retained failures that prevented returning a lease or completing a sweep.
    pub retained_failures: Vec<SweepFailure>,
}

impl SweepReport {
    /// Whether the sweep completed with no retained failures.
    pub fn ok(&self) -> bool {
        self.retained_failures.is_empty()
    }
}

/// Sweep ended leases and orphaned `barge.lease` stacks on one profile,
/// blocking on the per-profile advisory sweep lock.
///
/// # Errors
///
/// Returns [`LeaseError`] if Barge state cannot be read, the sweep lock cannot
/// be acquired, or runtime profile discovery fails.
pub fn sweep_profile_leases(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    profile: &str,
    options: &SweepOptions,
) -> Result<SweepReport, LeaseError> {
    let report = sweep_profile_leases_with_mode(
        barge,
        runtime,
        profile,
        SweepMode::Full,
        SweepLockMode::Blocking,
        options,
    )?
    .unwrap_or_else(|| SweepReport {
        barge_managed: barge.is_some(),
        ..SweepReport::default()
    });
    Ok(report)
}

/// Sweep ended leases on one profile without querying the runtime unless at
/// least one actionable ended lease exists on `profile`.
///
/// Uses a non-blocking per-profile sweep lock and returns an empty managed
/// report cleanly if another sweeper holds the lock.
///
/// # Errors
///
/// Returns [`LeaseError`] if Barge state cannot be read, the sweep lock file
/// fails with a non-contention I/O error, or runtime profile discovery fails.
pub fn sweep_ended_profile_leases(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    profile: &str,
    options: &SweepOptions,
) -> Result<SweepReport, LeaseError> {
    let report = sweep_profile_leases_with_mode(
        barge,
        runtime,
        profile,
        SweepMode::EndedOnly,
        SweepLockMode::TryLock,
        options,
    )?
    .unwrap_or_else(|| SweepReport {
        barge_managed: barge.is_some(),
        ..SweepReport::default()
    });
    Ok(report)
}

/// Sweep one profile with an explicit [`SweepMode`] and [`SweepLockMode`].
///
/// Returns `Ok(None)` when `lock_mode` is [`SweepLockMode::TryLock`] and
/// another sweeper currently holds the profile's sweep lock.
///
/// # Errors
///
/// Returns [`LeaseError`] if Barge state cannot be read, lock acquisition
/// fails, or runtime profile discovery fails.
pub fn sweep_profile_leases_with_mode(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    profile: &str,
    mode: SweepMode,
    lock_mode: SweepLockMode,
    options: &SweepOptions,
) -> Result<Option<SweepReport>, LeaseError> {
    let Some(barge) = barge else {
        return Ok(Some(SweepReport::default()));
    };

    if mode == SweepMode::EndedOnly {
        let initial_statuses = barge.container_status()?;
        if !has_ended_lease_on_profile(&initial_statuses, profile) {
            return Ok(Some(SweepReport {
                barge_managed: true,
                ..SweepReport::default()
            }));
        }
    }

    let lock_dir = resolve_lock_dir(barge.state_dir(), options.lock_dir.as_deref());
    let Some(_lock) = acquire_profile_sweep_lock(&lock_dir, profile, lock_mode)? else {
        return Ok(None);
    };

    // Always re-read Barge status after acquiring the sweep lock so a waiter
    // entering right after another sweeper finished sees already-returned
    // leases and skips redundant teardowns.
    let statuses = barge.container_status()?;
    if mode == SweepMode::EndedOnly && !has_ended_lease_on_profile(&statuses, profile) {
        return Ok(Some(SweepReport {
            barge_managed: true,
            ..SweepReport::default()
        }));
    }

    let running: BTreeSet<String> = runtime.running_profiles()?.into_iter().collect();
    let mut report = SweepReport {
        barge_managed: true,
        ..SweepReport::default()
    };

    if !running.contains(profile) {
        report.stopped_profiles.push(profile.to_owned());
        record_stopped_profile_leases(&statuses, profile, &mut report);
        return Ok(Some(report));
    }

    let mut known_ids: HashSet<String> = statuses.iter().map(|lease| lease.id.clone()).collect();
    report.profiles_swept.push(profile.to_owned());
    sweep_running_profile(
        barge,
        runtime,
        profile,
        mode,
        &statuses,
        &mut known_ids,
        &mut report,
    )?;
    Ok(Some(report))
}

/// Sweep ended leases and orphaned `barge.lease` stacks across every running
/// profile reported by `runtime`.
///
/// Fails closed if Barge state is unreadable before invoking runtime discovery.
///
/// # Errors
///
/// Returns [`LeaseError`] if Barge state cannot be read, lock acquisition
/// fails, or runtime profile discovery fails.
pub fn sweep_all_running_profiles(
    barge: Option<&Barge>,
    runtime: &dyn LeaseRuntime,
    options: &SweepOptions,
) -> Result<SweepReport, LeaseError> {
    let Some(barge) = barge else {
        return Ok(SweepReport::default());
    };
    // Fail closed on corrupt Barge state before invoking any runtime discovery.
    let _initial_statuses = barge.container_status()?;
    let running: BTreeSet<String> = runtime.running_profiles()?.into_iter().collect();
    let mut report = SweepReport {
        barge_managed: true,
        ..SweepReport::default()
    };
    let mut known_ids: HashSet<String> = HashSet::new();
    let lock_dir = resolve_lock_dir(barge.state_dir(), options.lock_dir.as_deref());

    for profile in &running {
        let _lock = acquire_profile_sweep_lock(&lock_dir, profile, SweepLockMode::Blocking)?;
        let statuses = barge.container_status()?;
        known_ids.extend(statuses.iter().map(|lease| lease.id.clone()));
        report.profiles_swept.push(profile.clone());
        sweep_running_profile(
            barge,
            runtime,
            profile,
            SweepMode::Full,
            &statuses,
            &mut known_ids,
            &mut report,
        )?;
    }

    let final_statuses = barge.container_status()?;
    let mut stopped = BTreeSet::new();
    for lease in &final_statuses {
        if is_actionable_ended_lease(lease) && !running.contains(&lease.profile) {
            stopped.insert(lease.profile.clone());
            record_stopped_lease(lease, &mut report);
        }
    }
    report.stopped_profiles = stopped.into_iter().collect();

    Ok(report)
}

/// Return whether `path` is confirmed to be a deleted checkout on a mounted
/// parent directory.
///
/// Returns `false` when `path` is empty, relative, contains `.`/`..`, names a
/// volume mount root (`/`, `/Volumes/<x>`, `/mnt/<x>`, `/media/<x>`), sits
/// under a missing parent (e.g. an unplugged volume), sits directly inside an
/// empty `/Volumes/<x>` stub, or still exists on disk.
pub fn is_checkout_confirmed_gone(path: &Path) -> bool {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return false;
    }
    if let Some(text) = path.to_str() {
        if text.trim().is_empty() || text.trim() != text {
            return false;
        }
    }
    if !path.is_absolute()
        || !path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
    {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    // Never treat an unmounted volume root (e.g. `/Volumes/Stash` or `/mnt/drive`)
    // as a deleted checkout merely because `/Volumes` or `/mnt` exists.
    if parent == Path::new("/")
        || parent == Path::new("/Volumes")
        || parent == Path::new("/mnt")
        || parent == Path::new("/media")
    {
        return false;
    }
    // Only confirm absence when the owning parent directory is present; if a
    // removable drive is unplugged, the parent path itself is absent.
    let parent_present = fs::metadata(parent).is_ok_and(|meta| meta.is_dir());
    if !parent_present {
        return false;
    }
    // A direct child of an empty `/Volumes/<name>` directory may be on a
    // mount point left behind after an abnormal unmount. Do not infer deletion
    // from that ambiguous stub.
    if parent.parent() == Some(Path::new("/Volumes")) {
        let Ok(mut entries) = fs::read_dir(parent) else {
            return false;
        };
        if !matches!(entries.next(), Some(Ok(_))) {
            return false;
        }
    }
    matches!(
        fs::symlink_metadata(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    )
}

/// Human-readable snake_case label for a [`ContainerEndReason`].
pub fn end_reason_label(reason: ContainerEndReason) -> &'static str {
    match reason {
        ContainerEndReason::OwnerEnded => "owner_ended",
        ContainerEndReason::HoldReleased => "hold_released",
    }
}

fn has_ended_lease_on_profile(statuses: &[ContainerLeaseStatus], profile: &str) -> bool {
    statuses
        .iter()
        .any(|lease| lease.profile == profile && is_actionable_ended_lease(lease))
}

fn is_actionable_ended_lease(lease: &ContainerLeaseStatus) -> bool {
    if lease.held {
        return false;
    }
    let Some(ending) = lease.ended else {
        return false;
    };
    if ending.reason == ContainerEndReason::OwnerEnded {
        if let ContainerOwner::Checkout(path) = &lease.owner {
            return is_checkout_confirmed_gone(path);
        }
    }
    true
}

fn record_stopped_profile_leases(
    statuses: &[ContainerLeaseStatus],
    profile: &str,
    report: &mut SweepReport,
) {
    for lease in statuses {
        if lease.profile == profile && is_actionable_ended_lease(lease) {
            record_stopped_lease(lease, report);
        }
    }
}

fn record_stopped_lease(lease: &ContainerLeaseStatus, report: &mut SweepReport) {
    report.retained_failures.push(SweepFailure {
        lease_id: lease.id.clone(),
        profile: lease.profile.clone(),
        project: lease.project.clone(),
        kind: SweepFailureKind::EndedLease,
        error: format!(
            "runtime profile `{}` is stopped; lease retained for retry",
            lease.profile
        ),
    });
}

fn sweep_running_profile(
    barge: &Barge,
    runtime: &dyn LeaseRuntime,
    profile: &str,
    mode: SweepMode,
    statuses: &[ContainerLeaseStatus],
    known_ids: &mut HashSet<String>,
    report: &mut SweepReport,
) -> Result<(), LeaseError> {
    for lease in statuses {
        if lease.profile != profile || !is_actionable_ended_lease(lease) {
            continue;
        }
        let Some(ending) = lease.ended else {
            continue;
        };
        reclaim_ended_lease(barge, runtime, lease, ending, report);
    }

    if mode == SweepMode::EndedOnly {
        return Ok(());
    }

    let containers = match runtime.list_containers(profile) {
        Ok(rows) => rows,
        Err(error) => {
            report.retained_failures.push(SweepFailure {
                lease_id: String::new(),
                profile: profile.to_owned(),
                project: String::new(),
                kind: SweepFailureKind::ProfileInventory,
                error: error.to_string(),
            });
            return Ok(());
        }
    };

    let mut candidate_orphans: Vec<(String, ObservedContainer)> = Vec::new();
    for row in containers {
        let Some(lease_id) = row.barge_lease.clone() else {
            continue;
        };
        if lease_id.trim().is_empty() || known_ids.contains(&lease_id) {
            continue;
        }
        candidate_orphans.push((lease_id, row));
    }

    if candidate_orphans.is_empty() {
        return Ok(());
    }

    // Re-read Barge status once before tearing down candidates so a lease
    // minted concurrently between step 1 and step 3 is never treated as orphan,
    // and collect every (profile, project) held by a live or retained lease.
    let mut held_projects: BTreeMap<String, String> = BTreeMap::new();
    for fresh in barge.container_status()? {
        known_ids.insert(fresh.id.clone());
        if fresh.profile == profile {
            held_projects.insert(fresh.project, fresh.id);
        }
    }
    candidate_orphans.retain(|(lease_id, _)| !known_ids.contains(lease_id));

    let mut by_project: BTreeMap<String, Vec<(String, ObservedContainer)>> = BTreeMap::new();
    for (lease_id, row) in candidate_orphans {
        let Some(project) = row
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
        else {
            report.retained_failures.push(SweepFailure {
                lease_id,
                profile: profile.to_owned(),
                project: row.name,
                kind: SweepFailureKind::OrphanContainer,
                error: "container carries `barge.lease` but has no project label".to_owned(),
            });
            continue;
        };
        by_project.entry(project).or_default().push((lease_id, row));
    }

    for (project, entries) in by_project {
        let lease_id = entries
            .first()
            .map(|(id, _)| id.clone())
            .unwrap_or_default();
        let container_names: Vec<String> =
            entries.iter().map(|(_, row)| row.name.clone()).collect();
        if let Some(holding_lease_id) = held_projects.get(&project) {
            report.skipped_orphans.push(SkippedOrphan {
                lease_id,
                held_by_lease_id: holding_lease_id.clone(),
                profile: profile.to_owned(),
                project: project.clone(),
                containers: container_names,
                reason: format!(
                    "project `{project}` on profile `{profile}` is currently held by Barge lease `{holding_lease_id}`; skipped orphan teardown"
                ),
            });
            continue;
        }
        let remove_volumes = group_checkout_confirmed_gone(&entries);
        match runtime.teardown_project(profile, &project, remove_volumes) {
            Ok(outcome) if outcome.is_ok() => {
                report.orphans_torn_down.push(SweptOrphan {
                    lease_id,
                    profile: profile.to_owned(),
                    project,
                    containers: container_names,
                    remove_volumes,
                    removed_count: outcome.removed_count,
                });
            }
            Ok(outcome) => {
                report.retained_failures.push(SweepFailure {
                    lease_id,
                    profile: profile.to_owned(),
                    project,
                    kind: SweepFailureKind::OrphanContainer,
                    error: outcome.failure_summary(),
                });
            }
            Err(error) => {
                report.retained_failures.push(SweepFailure {
                    lease_id,
                    profile: profile.to_owned(),
                    project,
                    kind: SweepFailureKind::OrphanContainer,
                    error: error.to_string(),
                });
            }
        }
    }

    Ok(())
}

fn reclaim_ended_lease(
    barge: &Barge,
    runtime: &dyn LeaseRuntime,
    lease: &ContainerLeaseStatus,
    ending: ContainerEnding,
    report: &mut SweepReport,
) {
    match runtime.teardown_project(&lease.profile, &lease.project, ending.remove_volumes) {
        Ok(outcome) if outcome.is_ok() => {
            if let Err(error) = barge.container_return_if(&lease.id, |current| match current {
                None => Ok(()),
                Some(current)
                    if current.revision == lease.revision
                        && !current.held
                        && current.ended == lease.ended
                        && current.liveness == lease.liveness =>
                {
                    Ok(())
                }
                Some(_) => Err(barge::Error::refused(
                    "lease was renewed or held during sweep",
                )),
            }) {
                report.retained_failures.push(SweepFailure {
                    lease_id: lease.id.clone(),
                    profile: lease.profile.clone(),
                    project: lease.project.clone(),
                    kind: SweepFailureKind::EndedLease,
                    error: format!(
                        "stack was torn down, but returning lease to Barge failed: {error}"
                    ),
                });
            } else {
                report.returned_leases.push(SweptLease {
                    id: lease.id.clone(),
                    profile: lease.profile.clone(),
                    project: lease.project.clone(),
                    reason: ending.reason,
                    remove_volumes: ending.remove_volumes,
                    removed_count: outcome.removed_count,
                });
            }
        }
        Ok(outcome) => {
            report.retained_failures.push(SweepFailure {
                lease_id: lease.id.clone(),
                profile: lease.profile.clone(),
                project: lease.project.clone(),
                kind: SweepFailureKind::EndedLease,
                error: outcome.failure_summary(),
            });
        }
        Err(error) => {
            report.retained_failures.push(SweepFailure {
                lease_id: lease.id.clone(),
                profile: lease.profile.clone(),
                project: lease.project.clone(),
                kind: SweepFailureKind::EndedLease,
                error: error.to_string(),
            });
        }
    }
}

fn group_checkout_confirmed_gone(entries: &[(String, ObservedContainer)]) -> bool {
    let mut saw_owner_path = false;
    for (_, row) in entries {
        let Some(owner) = row.owner_path.as_deref() else {
            return false;
        };
        saw_owner_path = true;
        if !is_checkout_confirmed_gone(owner) {
            return false;
        }
    }
    saw_owner_path
}
