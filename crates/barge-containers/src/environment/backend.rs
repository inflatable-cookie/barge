//! Backend identity and the environment inventory and transition seam.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::compose::{Compose, ComposeTarget, ProgressEvent, UpOptions};
use crate::parse::{ContainerStatus, COMPOSE_SERVICE_LABEL};
use crate::{BackendId, Error};

use super::ApplyMode;

/// Persisted identity of an engine context, with its selection source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BackendTarget {
    /// Backend identifier, including any transport-specific identity.
    pub engine: String,
    /// Exact profile, context, or caller-resolved endpoint coordinate.
    pub context: String,
    /// Where the selection came from.
    pub source: String,
}

impl BackendTarget {
    /// Record the exact context and how it was selected.
    pub fn new(engine: &BackendId, context: &str, source: &str) -> Result<Self, Error> {
        let target = Self {
            engine: engine.as_str().to_owned(),
            context: context.to_owned(),
            source: source.to_owned(),
        };
        if target.valid() {
            Ok(target)
        } else {
            Err(Error::InvalidSpec("invalid environment backend target"))
        }
    }

    pub(super) fn same_runtime(&self, other: &Self) -> bool {
        self.valid() && self.engine == other.engine && self.context == other.context
    }

    fn valid(&self) -> bool {
        [&self.engine, &self.context, &self.source]
            .into_iter()
            .all(|part| !part.trim().is_empty() && !part.contains('\0'))
    }
}

/// Kinds of runtime objects eligible for checkout retirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ResourceKind {
    /// Workload identified by its full container ID.
    Container,
    /// Network identified by its full engine ID.
    Network,
    /// Named volume.
    Volume,
}

impl ResourceKind {
    /// Engine noun for this resource kind.
    pub fn label(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Network => "network",
            Self::Volume => "volume",
        }
    }
}

/// An exact inventory object, with its observed ownership labels.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Resource {
    /// Engine object kind.
    pub kind: ResourceKind,
    /// Full engine ID, or engine volume name for a volume.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Labels read from the engine.
    pub labels: BTreeMap<String, String>,
    /// Engine state for a container.
    pub status: Option<ContainerStatus>,
    /// Engine image ID or digest, when reported.
    pub image: Option<String>,
    /// Image reference on the container, when reported.
    pub image_reference: Option<String>,
}

impl Resource {
    /// Construct one inventory object from a complete backend observation.
    pub fn new(
        kind: ResourceKind,
        id: String,
        name: String,
        labels: BTreeMap<String, String>,
        status: Option<ContainerStatus>,
    ) -> Self {
        Self {
            kind,
            id,
            name,
            labels,
            status,
            image: None,
            image_reference: None,
        }
    }

    /// Compose service name, if present on this workload.
    pub fn service(&self) -> Option<&str> {
        self.labels.get(COMPOSE_SERVICE_LABEL).map(String::as_str)
    }

    pub(super) fn identity(&self) -> (ResourceKind, &str) {
        (self.kind, &self.id)
    }
}

/// Observe and operate on a caller-selected environment engine.
///
/// Inventory covers all objects in the exact project, including stopped
/// containers, and errors if that inventory is unavailable. A mutation must
/// recheck the supplied object's ID and labels before affecting it. All
/// methods share the caller's deadline and cooperative project admission.
pub trait EnvironmentBackend {
    /// Exact engine and context targeted by these operations.
    fn target(&self) -> &BackendTarget;

    /// Read the project's complete inventory.
    fn inventory(&self, project: &str, deadline: Instant) -> Result<Vec<Resource>, Error>;

    /// Apply the caller's render with the requested recreation policy.
    fn apply(&self, project: &str, mode: ApplyMode, deadline: Instant) -> Result<(), Error>;

    /// Stop the supplied container, leaving its container and volumes.
    fn stop(&self, resource: &Resource, deadline: Instant) -> Result<(), Error>;

    /// Stop and remove a container, or remove the supplied network or volume.
    fn remove(&self, resource: &Resource, deadline: Instant) -> Result<(), Error>;
}

/// Environment operations backed by the Docker or nerdctl Compose adapter.
pub struct ComposeBackend<'progress> {
    compose: Compose,
    target: BackendTarget,
    up: UpOptions<'progress>,
    grace_secs: u32,
    progress: &'progress dyn Fn(ProgressEvent),
}

impl std::fmt::Debug for ComposeBackend<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComposeBackend")
            .field("target", &self.target)
            .field("project", &self.compose.environment_spec().project)
            .finish_non_exhaustive()
    }
}

impl<'progress> ComposeBackend<'progress> {
    /// Attach the exact resolved target coordinate and source to a Compose model.
    ///
    /// Use a Docker adapter with an explicit context or host, or the recorded
    /// context from the same Colima profile or direct nerdctl endpoint.
    pub fn new(
        compose: Compose,
        context: &str,
        source: &str,
        up: UpOptions<'progress>,
        grace_secs: u32,
        progress: &'progress dyn Fn(ProgressEvent),
    ) -> Result<Self, Error> {
        if !up.detached || up.remove_orphans {
            return Err(Error::InvalidSpec(
                "environment Compose up must be detached and keep project orphans",
            ));
        }
        if compose.environment_spec().files.is_empty() {
            return Err(Error::InvalidSpec(
                "environment Compose needs explicit files",
            ));
        }
        let engine = match &compose.environment_spec().target {
            ComposeTarget::Docker(engine) => {
                let target = engine.target().ok_or(Error::InvalidSpec(
                    "environment Docker requires an explicit context or host",
                ))?;
                if target.cli_args()[1] != context {
                    return Err(Error::InvalidSpec(
                        "Docker target differs from the recorded context",
                    ));
                }
                BackendId::docker_compose()
            }
            ComposeTarget::Nerdctl(engine) => match engine.colima_profile() {
                Some(profile) if profile == context => BackendId::colima_nerdctl(),
                Some(_) => {
                    return Err(Error::InvalidSpec(
                        "Colima profile differs from the recorded context",
                    ))
                }
                None => BackendId::nerdctl(),
            },
        };
        Ok(Self {
            compose,
            target: BackendTarget::new(&engine, context, source)?,
            up,
            grace_secs,
            progress,
        })
    }

    fn verify_project(&self, project: &str) -> Result<(), Error> {
        if self.compose.environment_spec().project == project {
            Ok(())
        } else {
            Err(Error::InvalidSpec(
                "environment project differs from the Compose spec",
            ))
        }
    }
}

impl EnvironmentBackend for ComposeBackend<'_> {
    fn target(&self) -> &BackendTarget {
        &self.target
    }

    fn inventory(&self, project: &str, deadline: Instant) -> Result<Vec<Resource>, Error> {
        self.verify_project(project)?;
        self.compose.environment_inventory(remaining(deadline)?)
    }

    fn apply(&self, project: &str, mode: ApplyMode, deadline: Instant) -> Result<(), Error> {
        self.verify_project(project)?;
        self.compose
            .environment_up(&self.up, mode, remaining(deadline)?, self.progress)
    }

    fn stop(&self, resource: &Resource, deadline: Instant) -> Result<(), Error> {
        self.compose
            .environment_stop(resource, self.grace_secs, remaining(deadline)?)
    }

    fn remove(&self, resource: &Resource, deadline: Instant) -> Result<(), Error> {
        self.compose
            .environment_remove(resource, self.grace_secs, remaining(deadline)?)
    }
}

pub(super) fn remaining(deadline: Instant) -> Result<Duration, Error> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(Error::Deadline("environment operation"))
}
