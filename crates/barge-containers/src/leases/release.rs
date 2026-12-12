//! Explicit teardown and return of ended container leases.

use super::{
    acquire_profile_sweep_lock, default_sweep_lock_dir, LeaseError, LeaseRuntime,
    ObservedContainer, SweepLockMode, TeardownFailure, TeardownOutcome,
};
use crate::colima::Colima;
use crate::compose::{Compose, ComposeSpec, PsScope};
use crate::Nerdctl;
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
    if found.ended.is_none() {
        return Err(Error::refused(format!(
            "Cannot release active container lease {id}: the owning stack is still running. Stop the consumer first."
        )));
    }

    let _lock = acquire_profile_sweep_lock(lock_dir, &found.profile, SweepLockMode::Blocking)
        .map_err(lock_error)?;

    // Re-read under the profile sweep lock so a concurrent sweeper's cleanup
    // or a returning consumer's lease renewal is observed before tearing down.
    let current = account.container_status()?;
    let Some(lease) = current.iter().find(|entry| entry.id == id).cloned() else {
        if current
            .iter()
            .any(|entry| entry.profile == found.profile && entry.project == found.project)
        {
            return Err(Error::refused(format!(
                "Container lease {id} was renewed by its owner and is now active"
            )));
        }
        return Err(Error::not_found(format!(
            "Container lease {id} was not found"
        )));
    };
    let Some(ending) = lease.ended else {
        return Err(Error::refused(format!(
            "Cannot release active container lease {id}: the owning stack is still running. Stop the consumer first."
        )));
    };

    let running = runtime.running_profiles().map_err(|error| {
        Error::refused(format!(
            "Could not check running container profiles: {error}"
        ))
    })?;
    if !running.iter().any(|profile| profile == &lease.profile) {
        return Err(Error::refused(format!(
            "Cannot release container lease {id}: profile {} is not running, so its stack cannot be verified or torn down",
            lease.profile
        )));
    }

    let outcome = runtime
        .teardown_project(&lease.profile, &lease.project, ending.remove_volumes)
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

    account.container_return(id)
}

/// Release an ended container lease using the host Colima runtime.
pub fn release_container(account: &Barge, id: &str) -> barge::Result<()> {
    let lock_dir = default_sweep_lock_dir(account.state_dir());
    release_container_with_runtime(account, &ColimaLeaseRuntime, &lock_dir, id)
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
