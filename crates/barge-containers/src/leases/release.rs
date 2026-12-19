//! Explicit teardown and return of ended container leases.

use super::{
    acquire_profile_sweep_lock, default_sweep_lock_dir, describe_container_owner, LeaseError,
    LeaseRuntime, ObservedContainer, SweepLockMode, TeardownFailure, TeardownOutcome,
};
use crate::colima::Colima;
use crate::compose::{Compose, ComposeSpec, PsScope};
use crate::Nerdctl;
use barge::container::{ContainerLeaseStatus, ContainerLiveness};
use barge::{Barge, Error};
use std::path::Path;
use std::time::Duration;

const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_GRACE_SECS: u32 = 10;

/// Colima-backed container runtime used by the host to coordinate
/// stack teardown before returning an ended container lease.
/// This runtime does not inventory orphan containers and cannot run full sweeps.
#[derive(Debug, Default)]
pub struct ColimaLeaseRuntime;

fn host_colima() -> Result<Colima, LeaseError> {
    let home = std::env::var_os("COLIMA_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| std::path::PathBuf::from(home).join(".colima"))
        })
        .ok_or_else(|| LeaseError::runtime("cannot determine Colima home directory"))?;
    Ok(Colima::new(home, "containerd"))
}

impl LeaseRuntime for ColimaLeaseRuntime {
    fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
        host_colima()?
            .running_nerdctl_profiles()
            .map_err(|error| LeaseError::runtime(error.to_string()))
    }

    fn profile_exists(&self, profile: &str) -> Result<bool, LeaseError> {
        host_colima()?
            .profile_info(profile)
            .map(|info| info.is_some())
            .map_err(|error| LeaseError::runtime(error.to_string()))
    }

    fn list_containers(&self, _profile: &str) -> Result<Vec<ObservedContainer>, LeaseError> {
        Err(LeaseError::runtime(
            "Colima release runtime does not inventory orphan containers",
        ))
    }

    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError> {
        let nerdctl = Nerdctl::colima(host_colima()?, profile)
            .map_err(|error| LeaseError::runtime(error.to_string()))?;
        let compose = Compose::new(ComposeSpec::new(nerdctl, project, Vec::new()))
            .map_err(|error| LeaseError::runtime(error.to_string()))?;
        teardown_compose_project(&compose, remove_volumes)
    }
}

/// Tear down a Compose project's containers and (when requested) its
/// project-owned volumes, then re-verify that no owned containers or volumes
/// remain.
pub fn teardown_compose_project(
    compose: &Compose,
    remove_volumes: bool,
) -> Result<TeardownOutcome, LeaseError> {
    let containers = compose
        .ps(PsScope::All, TEARDOWN_TIMEOUT)
        .map_err(|error| LeaseError::runtime(error.to_string()))?;

    let mut removed = 0usize;
    let mut failures = Vec::new();
    for container in &containers {
        match compose.remove_retained_container(&container.id, STOP_GRACE_SECS, TEARDOWN_TIMEOUT) {
            Ok(()) => removed += 1,
            Err(error) => failures.push(TeardownFailure::new(
                container.name.clone(),
                error.to_string(),
            )),
        }
    }

    // Discover project-owned volumes directly from the engine rather than
    // from currently present containers, so retries after container removal
    // (or leases whose containers were already gone) still remove and verify
    // every owned volume before returning the lease.
    if remove_volumes && failures.is_empty() {
        let volumes = compose
            .list_retained_volumes(TEARDOWN_TIMEOUT)
            .map_err(|error| LeaseError::runtime(error.to_string()))?;
        for volume in volumes {
            match compose.remove_retained_volume(&volume, TEARDOWN_TIMEOUT) {
                Ok(()) => removed += 1,
                Err(error) => failures.push(TeardownFailure::new(volume, error.to_string())),
            }
        }
    }

    if failures.is_empty() {
        let remaining = compose
            .ps(PsScope::All, TEARDOWN_TIMEOUT)
            .map_err(|error| LeaseError::runtime(error.to_string()))?;
        for survivor in remaining {
            failures.push(TeardownFailure::new(
                survivor.name,
                "container remained present after teardown",
            ));
        }
        if remove_volumes {
            let remaining_volumes = compose
                .list_retained_volumes(TEARDOWN_TIMEOUT)
                .map_err(|error| LeaseError::runtime(error.to_string()))?;
            for survivor in remaining_volumes {
                failures.push(TeardownFailure::new(
                    survivor,
                    "volume remained present after teardown",
                ));
            }
        }
    }

    if failures.is_empty() {
        Ok(TeardownOutcome::ok(removed))
    } else {
        Ok(TeardownOutcome::with_failures(removed, failures))
    }
}

/// Options for an explicit release. The default refuses an undetermined lease.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReleaseOptions {
    /// Tear down and return a lease whose owner Barge cannot establish as gone.
    /// Its volumes are kept. A live owner and a held lease are still refused.
    pub release_undetermined: bool,
}

/// Tear down an ended container lease's stack under the per-profile sweep lock,
/// following its recorded `remove_volumes` policy, and return the reservation
/// only when teardown completes cleanly.
///
/// Active leases, stopped profiles, and failed teardowns all keep the
/// reservation intact so capacity is never reassigned while containers remain.
pub fn release_container_with_runtime(
    account: &Barge,
    runtime: &dyn LeaseRuntime,
    lock_dir: &Path,
    id: &str,
) -> barge::Result<()> {
    release_container_with_runtime_options(
        account,
        runtime,
        lock_dir,
        id,
        ReleaseOptions::default(),
    )
}

/// Tear down and return a container lease with explicit [`ReleaseOptions`].
pub fn release_container_with_runtime_options(
    account: &Barge,
    runtime: &dyn LeaseRuntime,
    lock_dir: &Path,
    id: &str,
    options: ReleaseOptions,
) -> barge::Result<()> {
    release_container_announced(account, runtime, lock_dir, id, options, &mut |_| {})
}

/// Like [`release_container_with_runtime_options`], and before any teardown
/// hands `announce` one line naming the project, profile, recorded owner and
/// reason for releasing an undetermined lease.
pub fn release_container_announced(
    account: &Barge,
    runtime: &dyn LeaseRuntime,
    lock_dir: &Path,
    id: &str,
    options: ReleaseOptions,
    announce: &mut dyn FnMut(&str),
) -> barge::Result<()> {
    // Match the storage API's lease ID contract before reporting a missing ID.
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || !id.as_bytes()[0].is_ascii_alphanumeric()
    {
        return Err(Error::usage(format!("invalid container lease ID {id:?}")));
    }
    let initial = account.container_status()?;
    let Some(found) = initial.into_iter().find(|entry| entry.id == id) else {
        return Err(Error::not_found(format!(
            "Container lease {id} was not found"
        )));
    };
    release_policy(account, id, &found, options)?;

    let _lock = acquire_profile_sweep_lock(lock_dir, &found.profile, SweepLockMode::Blocking)
        .map_err(lock_error)?;

    // Re-read under the profile sweep lock so a concurrent sweeper's cleanup
    // or a returning consumer's lease renewal is observed before tearing down.
    let lease = current_lease(account, id, &found)?;
    let remove_volumes = release_policy(account, id, &lease, options)?;

    let running = runtime.running_profiles().map_err(|error| {
        Error::refused(format!(
            "Could not check running container profiles: {error}"
        ))
    })?;
    let profile_running = running.iter().any(|profile| profile == &lease.profile);
    if !profile_running && profile_is_known(runtime, &lease.profile)? {
        return Err(Error::refused(format!(
            "Cannot release container lease {id}: profile {} is not running, so its stack cannot be verified or torn down",
            lease.profile
        )));
    }
    // A profile that no longer exists has no stack left to tear down.
    if lease.liveness == ContainerLiveness::Undetermined {
        announce(&undetermined_notice(account, id, &lease));
    }
    if profile_running {
        teardown_for_release(runtime, &lease, remove_volumes)?;
    }

    // Eligibility is decided again and the reservation removed under the
    // account lock. A renewal or hold taken during teardown keeps it.
    let observed = found.revision;
    account.container_return_if(id, |current| match current {
        None => Ok(()),
        Some(lease) if lease.revision != observed => Err(renewed_during_release(id)),
        Some(lease) => release_policy(account, id, lease, options).map(|_| ()),
    })
}

/// Release an ended container lease using the host Colima runtime.
pub fn release_container(account: &Barge, id: &str) -> barge::Result<()> {
    release_container_with_options(account, id, ReleaseOptions::default())
}

/// Release a container lease using the host Colima runtime with explicit options.
pub fn release_container_with_options(
    account: &Barge,
    id: &str,
    options: ReleaseOptions,
) -> barge::Result<()> {
    release_container_with_options_announced(account, id, options, &mut |_| {})
}

/// Like [`release_container_with_options`], announcing an undetermined release
/// before teardown through `announce`.
pub fn release_container_with_options_announced(
    account: &Barge,
    id: &str,
    options: ReleaseOptions,
    announce: &mut dyn FnMut(&str),
) -> barge::Result<()> {
    let lock_dir = default_sweep_lock_dir(account.state_dir());
    release_container_announced(
        account,
        &ColimaLeaseRuntime,
        &lock_dir,
        id,
        options,
        announce,
    )
}

/// Tear down the stack of a lease whose profile is running. Teardown failure
/// keeps the reservation.
fn teardown_for_release(
    runtime: &dyn LeaseRuntime,
    lease: &ContainerLeaseStatus,
    remove_volumes: bool,
) -> barge::Result<()> {
    let outcome = runtime
        .teardown_project(&lease.profile, &lease.project, remove_volumes)
        .map_err(|error| {
            Error::refused(format!(
                "Could not tear down stack {} / {} (reservation kept): {error}",
                lease.profile, lease.project
            ))
        })?;
    if !outcome.is_ok() {
        return Err(Error::refused(format!(
            "Could not tear down stack {} / {} (reservation kept): {}",
            lease.profile,
            lease.project,
            outcome.failure_summary()
        )));
    }
    Ok(())
}

/// A renewal by the owner wins over the release. The reservation is kept.
fn renewed_during_release(id: &str) -> Error {
    Error::refused(format!(
        "Container lease {id} was renewed by its owner during release, so its reservation was kept"
    ))
}

/// The lease as it is now. A vanished lease whose project is recorded again
/// means its owner renewed the project under a new reservation.
fn current_lease(
    account: &Barge,
    id: &str,
    found: &ContainerLeaseStatus,
) -> barge::Result<ContainerLeaseStatus> {
    let current = account.container_status()?;
    if let Some(lease) = current.iter().find(|entry| entry.id == id) {
        if lease.revision != found.revision {
            return Err(renewed_during_release(id));
        }
        return Ok(lease.clone());
    }
    if current
        .iter()
        .any(|entry| entry.profile == found.profile && entry.project == found.project)
    {
        return Err(Error::refused(format!(
            "Container lease {id} was renewed by its owner and is now active"
        )));
    }
    Err(Error::not_found(format!(
        "Container lease {id} was not found"
    )))
}

/// Whether an explicit release of `lease` may proceed, and whether its volumes
/// go with the teardown. A held lease is never released. A live owner is
/// released only by its own ending, never as an undetermined owner, and an
/// undetermined owner keeps its volumes.
fn release_policy(
    account: &Barge,
    id: &str,
    lease: &ContainerLeaseStatus,
    options: ReleaseOptions,
) -> barge::Result<bool> {
    if lease.liveness == ContainerLiveness::Live && lease.ended.is_none() {
        return Err(Error::refused(format!(
            "Cannot release active container lease {id}: the owning stack is still running. Stop the consumer first."
        )));
    }
    if lease.held {
        return Err(Error::refused(format!(
            "Cannot release container lease {id}: a run holds it. Release the hold first."
        )));
    }
    match lease.liveness {
        ContainerLiveness::Undetermined => {
            if !options.release_undetermined {
                let reason = lease
                    .undetermined_reason
                    .as_deref()
                    .unwrap_or("liveness could not be determined");
                return Err(Error::refused(format!(
                    "Cannot release container lease {id} without confirmation: Barge cannot tell whether its owner {} is still running ({reason}). Release would tear down project {} in profile {} and keep its volumes.",
                    describe_container_owner(account, &lease.owner),
                    lease.project,
                    lease.profile
                )));
            }
            Ok(false)
        }
        ContainerLiveness::Live if options.release_undetermined => Err(Error::refused(format!(
            "Cannot release container lease {id} as undetermined: its owner {} is live. Only an undetermined owner is released this way.",
            describe_container_owner(account, &lease.owner)
        ))),
        ContainerLiveness::Live | ContainerLiveness::Ended => match lease.ended {
            Some(ending) => Ok(ending.remove_volumes),
            None => Err(Error::refused(format!(
                "Cannot release container lease {id}: its owner has no recorded ending."
            ))),
        },
    }
}

/// The line announced before an undetermined lease is released.
fn undetermined_notice(account: &Barge, id: &str, lease: &ContainerLeaseStatus) -> String {
    let reason = lease
        .undetermined_reason
        .as_deref()
        .unwrap_or("liveness could not be determined");
    format!(
        "Releasing undetermined container lease {id}: project {} in profile {}, recorded owner {}. Barge cannot tell whether the owner is still running ({reason}). Volumes are kept.",
        lease.project,
        lease.profile,
        describe_container_owner(account, &lease.owner)
    )
}

/// Whether the runtime knows `profile` in any state. A runtime error keeps the
/// reservation: the profile may still hold a stack.
fn profile_is_known(runtime: &dyn LeaseRuntime, profile: &str) -> barge::Result<bool> {
    runtime.profile_exists(profile).map_err(|error| {
        Error::refused(format!(
            "Could not check whether profile {profile} exists (reservation kept): {error}"
        ))
    })
}

fn lock_error(error: LeaseError) -> Error {
    match error {
        LeaseError::Barge(error) => error,
        LeaseError::Io {
            operation,
            path: Some(path),
            source,
        } => Error::io(operation, &path, &source),
        LeaseError::Io {
            operation,
            path: None,
            source,
        } => Error::io_message(format!("{operation}: {source}")),
        other => Error::refused(other.to_string()),
    }
}
