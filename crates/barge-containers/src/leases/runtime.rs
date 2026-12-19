//! Runtime seam for discovering running profiles, listing labelled containers,
//! and tearing down project stacks during lease sweeps.

use std::path::PathBuf;

use super::LeaseError;

/// One container observed on a runtime profile for lease and orphan sweeps.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObservedContainer {
    /// Container name.
    pub name: String,
    /// Compose or stack project name, if labelled.
    pub project: Option<String>,
    /// Value of the `barge.lease` label, if present.
    pub barge_lease: Option<String>,
    /// Host checkout or repository path that owns this container, if labelled.
    pub owner_path: Option<PathBuf>,
}

impl ObservedContainer {
    /// Create a container observation with only a container name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            project: None,
            barge_lease: None,
            owner_path: None,
        }
    }

    /// Set the Compose or stack project name.
    #[must_use]
    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Set the `barge.lease` label value.
    #[must_use]
    pub fn with_barge_lease(mut self, lease_id: impl Into<String>) -> Self {
        self.barge_lease = Some(lease_id.into());
        self
    }

    /// Set the host checkout or repository path that owns this container.
    #[must_use]
    pub fn with_owner_path(mut self, owner_path: impl Into<PathBuf>) -> Self {
        self.owner_path = Some(owner_path.into());
        self
    }
}

/// One resource that could not be removed during stack teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TeardownFailure {
    /// Name of the resource (container, volume, network), if known.
    pub resource: String,
    /// Human-readable error message.
    pub error: String,
}

impl TeardownFailure {
    /// Create a teardown failure entry.
    pub fn new(resource: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            resource: resource.into(),
            error: error.into(),
        }
    }
}

/// Outcome of tearing down one `(profile, project)` stack.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TeardownOutcome {
    /// Number of resources removed during teardown.
    pub removed_count: usize,
    /// Resources that failed to tear down.
    pub failed: Vec<TeardownFailure>,
}

impl TeardownOutcome {
    /// Create a clean teardown outcome with `removed_count` removed resources.
    pub fn ok(removed_count: usize) -> Self {
        Self {
            removed_count,
            failed: Vec::new(),
        }
    }

    /// Create a teardown outcome that recorded one or more failures.
    pub fn with_failures(removed_count: usize, failed: Vec<TeardownFailure>) -> Self {
        Self {
            removed_count,
            failed,
        }
    }

    /// Whether every resource in the stack tore down cleanly.
    pub fn is_ok(&self) -> bool {
        self.failed.is_empty()
    }

    /// Join all recorded failure messages into a single summary string.
    pub fn failure_summary(&self) -> String {
        if self.failed.is_empty() {
            return "container teardown did not complete cleanly".to_owned();
        }
        self.failed
            .iter()
            .map(|failure| failure.error.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Seam for runtime profile discovery, container inventory, and project teardown.
pub trait LeaseRuntime {
    /// List the names of runtime profiles that are currently running.
    ///
    /// # Errors
    ///
    /// Returns [`LeaseError`] if the runtime cannot be queried.
    fn running_profiles(&self) -> Result<Vec<String>, LeaseError>;

    /// Whether `profile` exists on the runtime, running or stopped.
    ///
    /// The default reports every profile as present, so a runtime that cannot
    /// tell keeps the stopped-profile refusal instead of returning a lease.
    ///
    /// # Errors
    ///
    /// Returns [`LeaseError`] if the profile list cannot be read.
    fn profile_exists(&self, _profile: &str) -> Result<bool, LeaseError> {
        Ok(true)
    }

    /// List containers on `profile` with their project, `barge.lease`, and
    /// owner checkout metadata.
    ///
    /// # Errors
    ///
    /// Returns [`LeaseError`] if the profile's container inventory cannot be read.
    fn list_containers(&self, profile: &str) -> Result<Vec<ObservedContainer>, LeaseError>;

    /// Names of every container in the `(profile, project)` stack, running or
    /// stopped. Releases show these before an operator confirms.
    ///
    /// The default reports that the runtime cannot list a stack, so a release
    /// says so rather than guessing a count.
    ///
    /// # Errors
    ///
    /// Returns [`LeaseError`] if the stack cannot be listed.
    fn project_containers(
        &self,
        _profile: &str,
        _project: &str,
    ) -> Result<Vec<String>, LeaseError> {
        Err(LeaseError::runtime(
            "this runtime cannot list the containers of a stack",
        ))
    }

    /// Tear down the `(profile, project)` stack, optionally removing volumes.
    ///
    /// # Errors
    ///
    /// Returns [`LeaseError`] if teardown could not be invoked or aborted.
    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError>;
}
