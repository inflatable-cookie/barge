//! Explicit teardown and return of ended container leases.

use super::{
    acquire_profile_sweep_lock, default_sweep_lock_dir, describe_container_owner, LeaseError,
    LeaseRuntime, ObservedContainer, SweepLockMode, TeardownFailure, TeardownOutcome,
};
use crate::colima::Colima;
use crate::compose::{Compose, ComposeSpec, PsScope};
use crate::Nerdctl;
use barge::container::{ContainerEndReason, ContainerLeaseStatus, ContainerLiveness};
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

    fn project_containers(&self, profile: &str, project: &str) -> Result<Vec<String>, LeaseError> {
        let compose = project_compose(profile, project)?;
        compose
            .ps(PsScope::All, TEARDOWN_TIMEOUT)
            .map(|containers| {
                containers
                    .into_iter()
                    .map(|container| container.name)
                    .collect()
            })
            .map_err(|error| LeaseError::runtime(error.to_string()))
    }

    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError> {
        let compose = project_compose(profile, project)?;
        teardown_compose_project(&compose, remove_volumes)
    }
}

/// The Compose view of one `(profile, project)` stack on the host Colima.
fn project_compose(profile: &str, project: &str) -> Result<Compose, LeaseError> {
    let nerdctl = Nerdctl::colima(host_colima()?, profile)
        .map_err(|error| LeaseError::runtime(error.to_string()))?;
    Compose::new(ComposeSpec::new(nerdctl, project, Vec::new()))
        .map_err(|error| LeaseError::runtime(error.to_string()))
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
/// A live owner with a released hold can return an empty stack without teardown.
/// Held leases, stopped profiles, and failed teardowns keep their reservation.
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
    // The refusal names the stack, so the operator sees what it holds before
    // they confirm. Listing is read-only and runs outside the account lock.
    if found.liveness == ContainerLiveness::Undetermined
        && !found.held
        && !options.release_undetermined
    {
        let stack = stack_containers(runtime, &found.profile, &found.project);
        return Err(unconfirmed_refusal(account, id, &found, Some(&stack)));
    }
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
    if lease.liveness == ContainerLiveness::Live && profile_running {
        match stack_containers(runtime, &lease.profile, &lease.project) {
            StackContainers::Listed(names) if names.is_empty() => {},
            StackContainers::Listed(names) => return Err(Error::refused(format!(
                "Cannot release container lease {id}: its stack has containers: {}. Stop the stack using the consumer that started it, then retry.", names.join(", ")
            ))),
            StackContainers::Unavailable(reason) => return Err(Error::refused(format!(
                "Cannot release container lease {id}: could not list its containers: {reason}"
            ))),
        }
    }
    if lease.liveness == ContainerLiveness::Undetermined {
        let stack = stack_containers(runtime, &lease.profile, &lease.project);
        announce(&undetermined_notice(account, id, &lease, &stack));
    }
    if profile_running && lease.liveness != ContainerLiveness::Live {
        teardown_for_release(runtime, &lease, remove_volumes)?;
    }

    // Eligibility is decided again and the reservation removed under the
    // account lock. A renewal or hold taken during teardown keeps it.
    let observed = found.revision;
    account.container_return_if(id, |current| match current {
        None => Ok(()),
        Some(current) if current.revision != observed => Err(renewed_during_release(id)),
        Some(current) if current.liveness != lease.liveness || current.ended != lease.ended => {
            Err(Error::refused(format!(
                "Container lease {id} changed during release, so its reservation was kept"
            )))
        }
        Some(current) => release_policy(account, id, current, options).map(|_| ()),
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
/// go with the teardown. A live owner requires a released-hold ending and a
/// separate empty-stack check under the profile lock. A held lease is never
/// released. An undetermined owner needs the flag and keeps its volumes. An ended owner follows its
/// recorded `remove_volumes` policy.
fn release_policy(
    account: &Barge,
    id: &str,
    lease: &ContainerLeaseStatus,
    options: ReleaseOptions,
) -> barge::Result<bool> {
    if lease.held {
        return Err(Error::refused(format!(
            "Cannot release container lease {id}: a run holds it. Release the hold first."
        )));
    }
    match lease.liveness {
        ContainerLiveness::Undetermined => {
            if !options.release_undetermined {
                return Err(unconfirmed_refusal(account, id, lease, None));
            }
            Ok(false)
        }
        ContainerLiveness::Ended => match lease.ended {
            Some(ending) => Ok(ending.remove_volumes),
            None => Err(Error::refused(format!(
                "Cannot release container lease {id}: its owner has no recorded ending."
            ))),
        },
        ContainerLiveness::Live
            if lease
                .ended
                .is_some_and(|ending| ending.reason == ContainerEndReason::HoldReleased) =>
        {
            Ok(false)
        }
        ContainerLiveness::Live => Err(live_refusal(account, id, lease)),
    }
}

/// The refusal for a lease whose owner Barge knows is live.
fn live_refusal(account: &Barge, id: &str, lease: &ContainerLeaseStatus) -> Error {
    Error::refused(format!(
        "Cannot release container lease {id}: its owner {} is live. Stop the consumer first.",
        describe_container_owner(account, &lease.owner)
    ))
}

/// The containers a stack holds, as far as the runtime can list them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackContainers {
    /// Names of every container in the stack, running or stopped. Empty when
    /// the profile no longer exists.
    Listed(Vec<String>),
    /// The runtime could not list the stack. The reason is kept for the operator.
    Unavailable(String),
}

/// What releasing an undetermined lease would tear down, shown to an operator
/// before they confirm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndeterminedReleasePreview {
    /// Lease ID.
    pub id: String,
    /// Project whose stack would be torn down.
    pub project: String,
    /// Runtime profile that holds the stack.
    pub profile: String,
    /// The recorded owner, as the release messages name it.
    pub owner: String,
    /// Why Barge cannot tell whether the owner is still running.
    pub reason: String,
    /// The stack's containers.
    pub stack: StackContainers,
}

/// Preview an undetermined lease's release on the host Colima runtime.
///
/// # Errors
///
/// Returns an error if the lease is missing or its owner is not undetermined.
pub fn undetermined_release_preview(
    account: &Barge,
    id: &str,
) -> barge::Result<UndeterminedReleasePreview> {
    undetermined_release_preview_with_runtime(account, &ColimaLeaseRuntime, id)
}

/// Preview an undetermined lease's release with an explicit runtime.
///
/// # Errors
///
/// Returns an error if the lease is missing or its owner is not undetermined.
pub fn undetermined_release_preview_with_runtime(
    account: &Barge,
    runtime: &dyn LeaseRuntime,
    id: &str,
) -> barge::Result<UndeterminedReleasePreview> {
    let lease = account
        .container_status()?
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| Error::not_found(format!("Container lease {id} was not found")))?;
    if lease.liveness != ContainerLiveness::Undetermined {
        return Err(Error::refused(format!(
            "Container lease {id} is not undetermined, so it has no undetermined release to preview."
        )));
    }
    Ok(UndeterminedReleasePreview {
        id: id.to_owned(),
        project: lease.project.clone(),
        profile: lease.profile.clone(),
        owner: describe_container_owner(account, &lease.owner),
        reason: reason_of(&lease).to_owned(),
        stack: stack_containers(runtime, &lease.profile, &lease.project),
    })
}

/// The stack's containers as the runtime can list them. A profile that no
/// longer exists has no stack.
fn stack_containers(runtime: &dyn LeaseRuntime, profile: &str, project: &str) -> StackContainers {
    match runtime.profile_exists(profile) {
        Ok(false) => StackContainers::Listed(Vec::new()),
        Err(error) => StackContainers::Unavailable(error.to_string()),
        Ok(true) => match runtime.project_containers(profile, project) {
            Ok(names) => StackContainers::Listed(names),
            Err(error) => StackContainers::Unavailable(error.to_string()),
        },
    }
}

/// One sentence describing a stack for an operator.
fn describe_stack(stack: &StackContainers) -> String {
    match stack {
        StackContainers::Listed(names) if names.is_empty() => {
            "Its stack has no containers.".to_owned()
        }
        StackContainers::Listed(names) => {
            let noun = if names.len() == 1 {
                "container"
            } else {
                "containers"
            };
            format!(
                "Its stack has {} {noun}: {}.",
                names.len(),
                names.join(", ")
            )
        }
        StackContainers::Unavailable(reason) => {
            format!("Barge could not list its containers: {reason}.")
        }
    }
}

/// The warning every undetermined release carries. Barge cannot see renewals by
/// a consumer built on a Barge that predates renewal tracking, so the operator
/// has to rule that out.
fn older_consumer_warning(project: &str) -> String {
    format!(
        "A consumer on a Barge older than this release can renew this lease without Barge seeing it; the release would then still remove its reservation and tear down its stack. Make sure nothing uses project {project} before you confirm."
    )
}

/// The refusal for an undetermined lease released without confirmation.
fn unconfirmed_refusal(
    account: &Barge,
    id: &str,
    lease: &ContainerLeaseStatus,
    stack: Option<&StackContainers>,
) -> Error {
    let stack_line = stack.map(|stack| format!(" {}", describe_stack(stack)));
    Error::refused(format!(
        "Cannot release container lease {id} without confirmation: Barge cannot tell whether its owner {} is still running ({}).{} Release would tear down project {} in profile {} and keep its volumes. {}",
        describe_container_owner(account, &lease.owner),
        reason_of(lease),
        stack_line.unwrap_or_default(),
        lease.project,
        lease.profile,
        older_consumer_warning(&lease.project),
    ))
}

/// The line announced before an undetermined lease is released.
fn undetermined_notice(
    account: &Barge,
    id: &str,
    lease: &ContainerLeaseStatus,
    stack: &StackContainers,
) -> String {
    format!(
        "Releasing undetermined container lease {id}: project {} in profile {}, recorded owner {}. Barge cannot tell whether the owner is still running ({}). {} Volumes are kept. {}",
        lease.project,
        lease.profile,
        describe_container_owner(account, &lease.owner),
        reason_of(lease),
        describe_stack(stack),
        older_consumer_warning(&lease.project),
    )
}

fn reason_of(lease: &ContainerLeaseStatus) -> &str {
    lease
        .undetermined_reason
        .as_deref()
        .unwrap_or("liveness could not be determined")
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
