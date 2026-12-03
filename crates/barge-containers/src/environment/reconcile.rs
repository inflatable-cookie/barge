//! Reconcile persisted lifecycle with exact ownership and engine observations.

use std::collections::BTreeSet;
use std::time::Instant;

use crate::parse::{parse_oneoff_label, ContainerHealth, ContainerLifecycle, COMPOSE_ONEOFF_LABEL};

use super::backend::remaining;
use super::ops::state_error;
use super::{Environment, EnvironmentRecord, Error, Lifecycle, Resource, ResourceKind};

/// A caller-supplied render identity and its expected long-lived services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desired {
    pub(super) fingerprint: String,
    services: BTreeSet<String>,
}

impl Desired {
    /// Supply the identity of the exact render used by the backend.
    pub fn new(fingerprint: &str, services: &[&str]) -> Result<Self, Error> {
        let named: BTreeSet<_> = services.iter().map(|value| (*value).to_owned()).collect();
        if fingerprint.trim().is_empty()
            || named.is_empty()
            || named.len() != services.len()
            || named.iter().any(|name| name.trim().is_empty())
        {
            return Err(Error::Refused(
                "a render fingerprint and distinct service names are required",
            ));
        }
        Ok(Self {
            fingerprint: fingerprint.to_owned(),
            services: named,
        })
    }
}

/// Reconciliation of the caller's record and observed engine objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// Neither a record nor any runtime objects exist.
    Missing,
    /// An active record and matching running workloads.
    Healthy,
    /// A live or pending environment differs from the supplied desired state.
    Drifted,
    /// Project objects exist without an environment record.
    Orphaned,
    /// A record has no running workload and needs no immediate transition.
    Stale,
    /// A different scope, owner, lease or backend protects the environment.
    ForeignHeld,
}

/// A read-only projection of one environment and its engine inventory.
#[derive(Debug)]
#[non_exhaustive]
pub struct View {
    /// Lifecycle and ownership classification.
    pub status: Status,
    /// Existing persisted record.
    pub record: Option<EnvironmentRecord>,
    /// Runtime objects observed in the project.
    pub resources: Vec<Resource>,
    /// A local or caller-managed hold or transition was observed.
    pub busy: bool,
}

impl Environment<'_> {
    /// Observe the record, holder state and engine without writing anything.
    ///
    /// The snapshot is advisory. Mutations repeat these observations under
    /// exclusive admission.
    pub fn reconcile(&self, desired: Option<&Desired>, deadline: Instant) -> Result<View, Error> {
        let record = self
            .state
            .read(self.scope)
            .map_err(state_error("read environment record"))?;
        let busy = self
            .state
            .busy(self.scope)
            .map_err(state_error("observe environment holds"))?;
        let resources = self.inventory(deadline)?;
        let status = self.classify(record.as_ref(), &resources, desired);
        Ok(View {
            status,
            record,
            resources,
            busy,
        })
    }

    pub(super) fn inventory(&self, deadline: Instant) -> Result<Vec<Resource>, Error> {
        remaining(deadline)?;
        let mut rows = self.backend.inventory(self.scope.project(), deadline)?;
        rows.sort_by(|a, b| a.identity().cmp(&b.identity()));
        rows.dedup();
        if rows.iter().any(|row| {
            row.id.is_empty()
                || row.name.is_empty()
                || (row.kind == ResourceKind::Container) != row.status.is_some()
        }) || rows
            .windows(2)
            .any(|pair| pair[0].identity() == pair[1].identity())
        {
            return Err(crate::Error::InvalidOutput(
                "invalid or conflicting environment inventory",
            )
            .into());
        }
        Ok(rows)
    }

    fn owns(&self, resource: &Resource, anchored: bool) -> bool {
        self.scope.owns(self.labels, &resource.labels)
            || (anchored
                && self
                    .scope
                    .standard_labels_only(self.labels, &resource.labels)
                && match resource.kind {
                    ResourceKind::Volume => {
                        super::named_volume_belongs_to(&resource.name, self.scope.project())
                    }
                    ResourceKind::Network => ["-", "_"].into_iter().any(|separator| {
                        resource.name == format!("{}{separator}default", self.scope.project())
                    }),
                    ResourceKind::Container => false,
                })
    }

    fn anchored(&self, record: Option<&EnvironmentRecord>, rows: &[Resource]) -> bool {
        record.is_some_and(|record| record.scope.as_ref() == Some(self.scope))
            || rows
                .iter()
                .any(|row| self.scope.owns(self.labels, &row.labels))
    }

    pub(super) fn check_ownership(
        &self,
        record: Option<&EnvironmentRecord>,
        rows: &[Resource],
    ) -> Result<(), Error> {
        let anchored = self.anchored(record, rows);
        if record.is_some_and(|row| !row.belongs_to(self.scope, self.backend.target()))
            || rows.iter().any(|row| !self.owns(row, anchored))
        {
            return Err(Error::Refused(
                "environment inventory or record has foreign or unproven ownership",
            ));
        }
        Ok(())
    }

    fn classify(
        &self,
        record: Option<&EnvironmentRecord>,
        rows: &[Resource],
        desired: Option<&Desired>,
    ) -> Status {
        if self.check_ownership(record, rows).is_err() {
            return Status::ForeignHeld;
        }
        let Some(record) = record else {
            return if rows.is_empty() {
                Status::Missing
            } else {
                Status::Orphaned
            };
        };
        if record.state == Lifecycle::Pending {
            return Status::Drifted;
        }
        if !rows.iter().any(is_live) {
            return Status::Stale;
        }
        let healthy = |row: &Resource| {
            running(row)
                && row.status.as_ref().is_some_and(|status| {
                    !matches!(
                        status.health,
                        ContainerHealth::Unhealthy | ContainerHealth::Starting
                    )
                })
        };
        let matches = desired.map_or_else(
            || {
                rows.iter().any(is_workload)
                    && rows.iter().filter(|row| is_workload(row)).all(healthy)
            },
            |desired| {
                record
                    .desired
                    .as_ref()
                    .is_none_or(|previous| previous == &desired.fingerprint)
                    && matches_services(rows, desired, healthy)
            },
        );
        if record.state == Lifecycle::Active && matches {
            Status::Healthy
        } else {
            Status::Drifted
        }
    }
}

pub(super) fn running(row: &Resource) -> bool {
    row.status
        .as_ref()
        .is_some_and(|status| status.lifecycle == ContainerLifecycle::Running)
}

pub(super) fn is_live(row: &Resource) -> bool {
    row.status.as_ref().is_some_and(|status| {
        !matches!(
            status.lifecycle,
            ContainerLifecycle::Created | ContainerLifecycle::Exited
        )
    })
}

pub(super) fn is_workload(row: &Resource) -> bool {
    row.kind == ResourceKind::Container
        && !row
            .labels
            .get(COMPOSE_ONEOFF_LABEL)
            .is_some_and(|value| parse_oneoff_label(value))
}

pub(super) fn matches_services(
    rows: &[Resource],
    desired: &Desired,
    ready: impl Fn(&Resource) -> bool,
) -> bool {
    let mut services = BTreeSet::new();
    for row in rows.iter().filter(|row| is_workload(row)) {
        let Some(service) = row.service() else {
            return false;
        };
        if !ready(row) || !desired.services.contains(service) {
            return false;
        }
        services.insert(service);
    }
    services.len() == desired.services.len()
}
