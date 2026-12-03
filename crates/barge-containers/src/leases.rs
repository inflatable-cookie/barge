//! Container lease coordination, wait/retry loops, ended-lease reclaim, orphan
//! sweeps, and checkout lease-ID recording.
//!
//! Coordinates per-profile worker and interactive container leases against a
//! [`Barge`] account, tears down ended or orphaned `barge.lease` stacks through
//! [`LeaseRuntime`] before returning leases, and passes through as unmanaged
//! when Barge is absent or a profile is not declared in
//! `container-profiles.json`.

mod acquire;
mod lock;
mod record;
mod runtime;
mod sweep;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use barge::container::{
    ContainerClass, ContainerEndReason, ContainerLease, ContainerLeaseOutcome,
    ContainerLeaseRequest, ContainerLeaseStatus, ContainerOwner,
};
use barge::{Barge, ErrorKind};

pub use acquire::{
    acquire_container_lease, acquire_container_lease_with_notice, describe_container_owner,
    resolve_worker_slot_holders, LeaseAcquireOptions, LeaseAcquireOutcome, LeasePoolFull,
    LeaseWaitNotice, WorkerSlotHolder, DEFAULT_LEASE_WAIT, DEFAULT_LEASE_WAIT_SLICE,
};
pub use lock::{
    acquire_profile_sweep_lock, default_sweep_lock_dir, profile_sweep_lock_path, ProfileSweepLock,
    SweepLockMode, DEFAULT_SWEEP_LOCKS_DIR,
};
pub use record::{lease_record_path, record_lease, recorded_lease, BARGE_LEASE_LABEL};
pub use runtime::{LeaseRuntime, ObservedContainer, TeardownFailure, TeardownOutcome};
pub use sweep::{
    end_reason_label, is_checkout_confirmed_gone, sweep_all_running_profiles,
    sweep_ended_profile_leases, sweep_profile_leases, sweep_profile_leases_with_mode,
    SkippedOrphan, SweepFailure, SweepFailureKind, SweepMode, SweepOptions, SweepReport,
    SweptLease, SweptOrphan,
};

/// Errors returned by container lease coordination, sweeps, and record helpers.
#[derive(Debug)]
#[non_exhaustive]
pub enum LeaseError {
    /// The underlying Barge account operation failed.
    Barge(barge::Error),
    /// A filesystem or lock I/O operation failed.
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Related path, if any.
        path: Option<PathBuf>,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// Caller supplied an invalid profile, project, or lease identifier.
    InvalidInput(String),
    /// A [`LeaseRuntime`] operation failed.
    Runtime(String),
    /// The profile's worker lease pool remained full after waiting.
    Full(LeasePoolFull),
}

impl LeaseError {
    /// Construct an [`LeaseError::InvalidInput`] error.
    pub fn invalid_input(reason: impl Into<String>) -> Self {
        Self::InvalidInput(reason.into())
    }

    /// Construct a [`LeaseError::Runtime`] error for [`LeaseRuntime`] implementations.
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Barge(error) => fmt::Display::fmt(error, f),
            Self::Io {
                operation,
                path: Some(path),
                source,
            } => write!(f, "cannot {operation} `{}`: {source}", path.display()),
            Self::Io {
                operation,
                path: None,
                source,
            } => write!(f, "cannot {operation}: {source}"),
            Self::InvalidInput(reason) | Self::Runtime(reason) => f.write_str(reason),
            Self::Full(full) => fmt::Display::fmt(full, f),
        }
    }
}

impl std::error::Error for LeaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Barge(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            Self::InvalidInput(_) | Self::Runtime(_) | Self::Full(_) => None,
        }
    }
}

impl From<barge::Error> for LeaseError {
    fn from(error: barge::Error) -> Self {
        Self::Barge(error)
    }
}

/// Typed inputs used to classify a container session as interactive or worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerClassContext {
    /// Whether the checkout is a linked worktree rather than a primary checkout.
    pub is_worktree: bool,
    /// Whether the container session is ephemeral.
    pub is_ephemeral: bool,
    /// Whether the session is running in a CI environment.
    pub is_ci: bool,
    /// Whether the session is a detached worker rather than an interactive shell.
    pub is_detached_worker: bool,
    /// Whether the session is a release builder or worker-only profile.
    pub is_release_builder: bool,
}

impl ContainerClassContext {
    /// Create a default interactive classification context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark whether the session runs in a worktree.
    #[must_use]
    pub fn worktree(mut self, value: bool) -> Self {
        self.is_worktree = value;
        self
    }

    /// Mark whether the session is ephemeral.
    #[must_use]
    pub fn ephemeral(mut self, value: bool) -> Self {
        self.is_ephemeral = value;
        self
    }

    /// Mark whether the session runs in CI.
    #[must_use]
    pub fn ci(mut self, value: bool) -> Self {
        self.is_ci = value;
        self
    }

    /// Mark whether the session is a detached worker.
    #[must_use]
    pub fn detached_worker(mut self, value: bool) -> Self {
        self.is_detached_worker = value;
        self
    }

    /// Mark whether the session is a release builder or worker-only profile.
    #[must_use]
    pub fn release_builder(mut self, value: bool) -> Self {
        self.is_release_builder = value;
        self
    }
}

/// Resolve whether a container session uses an interactive or worker Barge lease.
pub fn resolve_container_class(ctx: ContainerClassContext) -> ContainerClass {
    if ctx.is_worktree
        || ctx.is_ephemeral
        || ctx.is_ci
        || ctx.is_detached_worker
        || ctx.is_release_builder
    {
        ContainerClass::Worker
    } else {
        ContainerClass::Interactive
    }
}

/// Interpret a standard `CI` environment variable value (`Some("1")`,
/// `Some("true")`, etc., treating empty, `"0"`, and `"false"` as non-CI).
pub fn is_ci_env_value(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
    })
}

/// Open the host Barge account, returning `Ok(None)` when Barge is unconfigured
/// or unavailable on this machine (`NotFound` or `Unsupported`).
///
/// Unreadable or corrupt state (`UnknownState`, `Io`) surfaces as an error so
/// an orphan sweep never runs against an empty fallback lease list.
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] for any Barge error other than
/// [`ErrorKind::NotFound`] and [`ErrorKind::Unsupported`].
pub fn open_host_barge() -> Result<Option<Barge>, LeaseError> {
    classify_open_barge_result(Barge::open())
}

/// Classify a [`Barge::open`] result into unmanaged (`Ok(None)`) versus a
/// fatal state error.
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] for any error other than
/// [`ErrorKind::NotFound`] and [`ErrorKind::Unsupported`].
pub fn classify_open_barge_result(
    result: Result<Barge, barge::Error>,
) -> Result<Option<Barge>, LeaseError> {
    match result {
        Ok(barge) => Ok(Some(barge)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::Unsupported) => {
            Ok(None)
        }
        Err(error) => Err(LeaseError::Barge(error)),
    }
}

/// Resolve the Barge owner for `checkout`: [`ContainerOwner::Worktree`] if it
/// matches an active Barge worktree lease root, otherwise
/// [`ContainerOwner::Checkout`].
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] if Barge's worktree status cannot be read.
pub fn resolve_container_owner(
    barge: &Barge,
    checkout: &Path,
    invocation_cwd: &Path,
) -> Result<ContainerOwner, LeaseError> {
    let canonical = canonical_or_absolute(checkout, invocation_cwd);
    let pools = barge.worktree_status(None)?;
    for pool in pools {
        for root in pool.roots {
            let Some(lease_id) = root.lease_id.as_deref() else {
                continue;
            };
            if root_matches_checkout(barge, lease_id, &root.path, &canonical) {
                return Ok(ContainerOwner::Worktree(lease_id.to_owned()));
            }
        }
    }
    Ok(ContainerOwner::Checkout(canonical))
}

/// Look up the lease recorded for `(profile, project)`, ended or live.
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] if Barge's container status cannot be read.
pub fn find_lease(
    barge: &Barge,
    profile: &str,
    project: &str,
) -> Result<Option<ContainerLeaseStatus>, LeaseError> {
    Ok(barge
        .container_status()?
        .into_iter()
        .find(|lease| lease.profile == profile && lease.project == project))
}

/// Hold the lease `owner`'s stack already has.
///
/// Never reserves a slot for a stack that has none, and leaves another owner's
/// lease alone. If `owner`'s lease ended only because its prior hold was
/// released, it is renewed under a fresh ID without tearing down the stack.
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] if reading status or updating the lease fails.
pub fn hold_existing_lease(
    barge: &Barge,
    profile: &str,
    project: &str,
    owner: &ContainerOwner,
) -> Result<Option<ContainerLease>, LeaseError> {
    let Some(found) = find_lease(barge, profile, project)? else {
        return Ok(None);
    };
    if &found.owner != owner
        || found
            .ended
            .is_some_and(|ending| ending.reason == ContainerEndReason::OwnerEnded)
    {
        return Ok(None);
    }
    let request = ContainerLeaseRequest {
        profile: profile.to_owned(),
        project: project.to_owned(),
        owner: owner.clone(),
        class: found.class,
        hold: true,
        wait: None,
    };
    let outcome = match acquire::renew_released_lease(barge, &request)? {
        Some(renewed) => renewed,
        None if found.ended.is_none() => match barge.container_lease(&request)? {
            ContainerLeaseOutcome::Leased(lease) => LeaseAcquireOutcome::Leased(lease),
            ContainerLeaseOutcome::NotManaged | ContainerLeaseOutcome::Full { .. } => {
                LeaseAcquireOutcome::NotManaged
            }
        },
        None => LeaseAcquireOutcome::NotManaged,
    };
    Ok(match outcome {
        LeaseAcquireOutcome::Leased(lease) => Some(lease),
        LeaseAcquireOutcome::NotManaged => None,
    })
}

/// Immediately return a known Barge container lease ID.
///
/// Idempotent no-op when already returned or when `barge` is `None`.
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] for errors other than [`ErrorKind::NotFound`].
pub fn return_lease_by_id(barge: Option<&Barge>, lease_id: &str) -> Result<(), LeaseError> {
    let Some(barge) = barge else {
        return Ok(());
    };
    match barge.container_return(lease_id) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(LeaseError::Barge(error)),
    }
}

/// Look up `(profile, project)` in Barge and return its lease if present.
///
/// Returns `Ok(true)` if a lease was found and returned, or `Ok(false)` when
/// absent or when `barge` is `None`.
///
/// # Errors
///
/// Returns [`LeaseError::Barge`] if reading status or returning the lease fails.
pub fn return_lease_for_project(
    barge: Option<&Barge>,
    profile: &str,
    project: &str,
) -> Result<bool, LeaseError> {
    let Some(barge) = barge else {
        return Ok(false);
    };
    let statuses = barge.container_status()?;
    let Some(found) = statuses
        .into_iter()
        .find(|lease| lease.profile == profile && lease.project == project)
    else {
        return Ok(false);
    };
    barge.container_return(&found.id)?;
    Ok(true)
}

fn canonical_or_absolute(path: &Path, invocation_cwd: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    invocation_cwd.join(path)
}

fn root_matches_checkout(
    barge: &Barge,
    lease_id: &str,
    root_path: &Path,
    canonical_checkout: &Path,
) -> bool {
    let mut candidates = vec![root_path.to_path_buf(), root_path.join("checkout")];
    if let Ok(lease) = barge.worktree_lease_by_id(lease_id) {
        candidates.push(PathBuf::from(lease.path));
    }
    candidates.into_iter().any(|candidate| {
        fs::canonicalize(&candidate)
            .map(|resolved| resolved == canonical_checkout)
            .unwrap_or_else(|_| candidate == canonical_checkout)
    })
}
