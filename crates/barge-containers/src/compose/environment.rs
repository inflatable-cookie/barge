//! Complete project inventory and exact-object mutations for environment custody.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use crate::cli_support::{require_success, validate_name};
use crate::environment::{ApplyMode, Resource, ResourceKind};
use crate::parse::{
    parse_full_container_id, ContainerStatus, InspectedContainer, COMPOSE_PROJECT_LABEL,
};
use crate::Error;

use super::teardown::is_active;
use super::{checked_output, Budget, Compose, ComposeSpec, ProgressEvent, UpMode, UpOptions};

impl Compose {
    pub(crate) fn environment_spec(&self) -> &ComposeSpec {
        &self.spec
    }

    pub(crate) fn environment_up(
        &self,
        options: &UpOptions<'_>,
        mode: ApplyMode,
        timeout: Duration,
        progress: &dyn Fn(ProgressEvent),
    ) -> Result<(), Error> {
        let mode = match mode {
            ApplyMode::Preserve => UpMode::Preserve,
            ApplyMode::Recreate => UpMode::Reconcile,
        };
        self.up_inner(options, mode, timeout, &mut |event| progress(event))
    }

    pub(crate) fn environment_inventory(&self, timeout: Duration) -> Result<Vec<Resource>, Error> {
        let budget = Budget::new(timeout, "inventory environment resources")?;
        let ids = self.project_ids(budget)?;
        let containers = self.inspect_ids(&ids.iter().map(String::as_str).collect(), budget)?;
        let mut resources = containers
            .into_iter()
            .map(|row| {
                let status = workload_status(&row);
                let mut resource = Resource::new(
                    ResourceKind::Container,
                    row.id,
                    row.name,
                    row.labels,
                    Some(status),
                );
                resource.image = row.image;
                resource.image_reference = row.image_reference;
                resource
            })
            .collect::<Vec<_>>();
        for kind in [ResourceKind::Network, ResourceKind::Volume] {
            for id in self.project_objects(kind, budget)? {
                resources.push(self.inspect_object(
                    kind,
                    &id,
                    self.networks_listed_by_name(kind),
                    budget,
                )?);
            }
        }
        Ok(resources)
    }

    pub(crate) fn environment_stop(
        &self,
        resource: &Resource,
        grace_secs: u32,
        timeout: Duration,
    ) -> Result<(), Error> {
        const OP: &str = "stop environment container";
        let budget = Budget::new(timeout, OP)?;
        let Some(container) = self.verify_container(resource, budget)? else {
            return Ok(());
        };
        if !is_active(&container) {
            return Ok(());
        }
        let grace = grace_secs.to_string();
        let status = self
            .runtime(&["stop", "--time", &grace, &resource.id], budget, OP)?
            .status()?;
        require_success(OP, status)
    }

    pub(crate) fn environment_remove(
        &self,
        resource: &Resource,
        grace_secs: u32,
        timeout: Duration,
    ) -> Result<(), Error> {
        const OP: &str = "remove environment resource";
        let budget = Budget::new(timeout, OP)?;
        if resource.kind == ResourceKind::Container {
            if let Some(container) = self.verify_container(resource, budget)? {
                self.remove_owned_container(&container, grace_secs, budget)?;
            }
            return Ok(());
        }
        let lookup = if self.networks_listed_by_name(resource.kind) {
            &resource.name
        } else {
            &resource.id
        };
        match self.inspect_object(resource.kind, &resource.id, false, budget) {
            Ok(current) if current == *resource => {}
            Ok(_) => {
                return Err(Error::InvalidOutput(
                    "environment ownership changed before removal",
                ))
            }
            Err(Error::Failed { .. })
                if !self
                    .project_objects(resource.kind, budget)?
                    .contains(lookup) =>
            {
                return Ok(())
            }
            Err(error) => return Err(error),
        }
        let status = self
            .runtime(&[resource.kind.label(), "rm", &resource.id], budget, OP)?
            .status()?;
        require_success(OP, status)
    }

    fn verify_container(
        &self,
        resource: &Resource,
        budget: Budget<'_>,
    ) -> Result<Option<InspectedContainer>, Error> {
        if resource.kind != ResourceKind::Container
            || parse_full_container_id(&resource.id).as_deref() != Some(&resource.id)
        {
            return Err(Error::InvalidSpec(
                "environment mutation requires a full container ID",
            ));
        }
        let current = self.current_container(&resource.id, budget)?;
        if current.as_ref().is_some_and(|row| {
            row.labels != resource.labels
                || row.name != resource.name
                || row.labels.get(COMPOSE_PROJECT_LABEL) != Some(&self.spec.project)
        }) {
            return Err(Error::InvalidOutput(
                "environment container ownership changed",
            ));
        }
        Ok(current)
    }

    fn project_objects(
        &self,
        kind: ResourceKind,
        budget: Budget<'_>,
    ) -> Result<Vec<String>, Error> {
        const OP: &str = "list environment networks or volumes";
        let filter = format!("label={COMPOSE_PROJECT_LABEL}={}", self.spec.project);
        let by_name = self.networks_listed_by_name(kind);
        let mut args = vec![kind.label(), "ls", "--filter", &filter];
        if by_name {
            // nerdctl 2.3.1 always truncates network ls IDs and has no
            // --no-trunc flag. Inspect each name to resolve its full ID.
            args.extend(["--format", "{{.Name}}"]);
        } else {
            args.push("--quiet");
            if kind == ResourceKind::Network {
                args.push("--no-trunc");
            }
        }
        let output = checked_output(self.runtime(&args, budget, OP)?, OP)?;
        let stdout = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid environment resource listing"))?;
        stdout
            .lines()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| {
                if kind == ResourceKind::Network && !by_name {
                    return parse_full_container_id(id)
                        .ok_or(Error::InvalidOutput("partial environment network ID"));
                }
                validate_name(id)?;
                Ok(id.to_owned())
            })
            .collect()
    }

    fn inspect_object(
        &self,
        kind: ResourceKind,
        lookup: &str,
        by_name: bool,
        budget: Budget<'_>,
    ) -> Result<Resource, Error> {
        const OP: &str = "inspect environment network or volume";
        validate_name(lookup)?;
        let output = checked_output(
            self.runtime(&[kind.label(), "inspect", lookup], budget, OP)?,
            OP,
        )?;
        let mut rows: Vec<NamedObject> = serde_json::from_slice(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid environment resource inspect output"))?;
        if rows.len() != 1 {
            return Err(Error::InvalidOutput(
                "expected one inspected environment resource",
            ));
        }
        let row = rows.pop().ok_or(Error::InvalidOutput(
            "missing inspected environment resource",
        ))?;
        let id = if kind == ResourceKind::Network {
            row.id
                .as_deref()
                .and_then(parse_full_container_id)
                .ok_or(Error::InvalidOutput("missing full environment network ID"))?
        } else {
            row.name.clone()
        };
        let observed = if by_name { row.name.as_str() } else { &id };
        let labels = row.labels.unwrap_or_default();
        if observed != lookup
            || row.name.is_empty()
            || labels.get(COMPOSE_PROJECT_LABEL) != Some(&self.spec.project)
        {
            return Err(Error::InvalidOutput(
                "environment resource identity or project differs",
            ));
        }
        Ok(Resource::new(kind, id, row.name, labels, None))
    }

    fn networks_listed_by_name(&self, kind: ResourceKind) -> bool {
        self.is_nerdctl() && kind == ResourceKind::Network
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct NamedObject {
    #[serde(alias = "ID")]
    id: Option<String>,
    name: String,
    labels: Option<BTreeMap<String, String>>,
}

fn workload_status(row: &InspectedContainer) -> ContainerStatus {
    if row.status.is_empty() {
        return ContainerStatus::from("created");
    }
    let mut status = ContainerStatus::from(row.status.as_str());
    status.health = row.health;
    status
}
