//! Decode Compose inventory and inspect the exact engine IDs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;

use crate::parse::{
    parse_full_container_id, parse_inspected_containers, ContainerStatus, InspectMode,
    InspectedContainer, COMPOSE_PROJECT_LABEL, COMPOSE_SERVICE_LABEL,
};
use crate::Error;

use super::{checked_output, Budget, Compose};

/// One container from Compose ps.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ComposeContainer {
    /// Full engine container ID.
    pub id: String,
    /// Container name.
    pub name: String,
    /// Compose service name.
    pub service: String,
    /// Lifecycle and health, with the engine's original state text.
    pub state: ContainerStatus,
    /// Engine labels.
    pub labels: BTreeMap<String, String>,
    /// Exposed or published container ports.
    pub ports: Vec<ComposePort>,
}

/// One port in the Docker-compatible Compose JSON listing.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct ComposePort {
    /// Bind address, empty for an unpublished port or unspecified address.
    #[serde(rename = "URL", default)]
    pub host_address: String,
    /// Port inside the container.
    #[serde(rename = "TargetPort")]
    pub container_port: u16,
    /// Host port. Zero means the port is only exposed inside the container.
    #[serde(rename = "PublishedPort", default)]
    pub host_port: u16,
    /// Transport protocol (for example, tcp).
    #[serde(rename = "Protocol")]
    pub protocol: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Row {
    #[serde(rename = "ID", alias = "Id")]
    id: String,
    name: String,
    #[serde(default)]
    service: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    health: String,
    labels: Option<BTreeMap<String, String>>,
    publishers: Option<Vec<ComposePort>>,
}

/// Which containers to include in Compose ps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PsScope {
    /// The engine's default running container selection.
    #[default]
    Running,
    /// Include stopped containers.
    All,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Listing {
    Array(Vec<Row>),
    Object(Row),
    Empty,
}

impl Compose {
    /// Read container rows from the project's Compose model.
    pub fn ps(&self, scope: PsScope, timeout: Duration) -> Result<Vec<ComposeContainer>, Error> {
        const OP: &str = "compose ps";
        let budget = Budget::new(timeout, OP)?;
        let mut args = vec!["ps".into(), "--format=json".into()];
        if scope == PsScope::All {
            args.push("--all".into());
        }
        let output = checked_output(self.compose(&args, &self.spec.env, budget, OP)?, OP)?;
        let rows = decode(&output.stdout)?;
        // nerdctl 2.3.1 (and older Docker Compose versions) omits Labels.
        // Inspect full IDs rather than looking up a potentially reused name.
        let missing: BTreeSet<_> = rows
            .iter()
            .filter(|row| row.labels.is_none())
            .map(|row| row.id.as_str())
            .collect();
        let mut labels_by_id: BTreeMap<_, _> = self
            .inspect_ids(&missing, budget)?
            .into_iter()
            .map(|container| (container.id, container.labels))
            .collect();
        rows.into_iter()
            .map(|row| {
                let labels = row
                    .labels
                    .or_else(|| labels_by_id.remove(&row.id))
                    .ok_or(Error::InvalidOutput("Compose container labels are missing"))?;
                if labels
                    .get(COMPOSE_PROJECT_LABEL)
                    .is_some_and(|project| project != &self.spec.project)
                {
                    return Err(Error::InvalidOutput(
                        "Compose inventory returned a foreign project",
                    ));
                }
                let service = if row.service.is_empty() {
                    labels
                        .get(COMPOSE_SERVICE_LABEL)
                        .cloned()
                        .ok_or(Error::InvalidOutput("Compose container service is missing"))?
                } else {
                    row.service
                };
                let mut state = if row.state.is_empty() {
                    row.status
                } else {
                    row.state
                };
                if state.is_empty() {
                    return Err(Error::InvalidOutput("Compose container state is missing"));
                }
                if matches!(row.health.as_str(), "starting" | "healthy" | "unhealthy")
                    && !state.contains(" (")
                {
                    state.push_str(" (");
                    if row.health == "starting" {
                        state.push_str("health: ");
                    }
                    state.push_str(&row.health);
                    state.push(')');
                }
                Ok(ComposeContainer {
                    id: row.id,
                    name: row.name,
                    service,
                    state: state.into(),
                    labels,
                    ports: row.publishers.unwrap_or_default(),
                })
            })
            .collect()
    }

    pub(super) fn project_ids(&self, budget: Budget) -> Result<BTreeSet<String>, Error> {
        const OP: &str = "list Compose project IDs";
        let filter = format!("label={COMPOSE_PROJECT_LABEL}={}", self.spec.project);
        let output = checked_output(
            self.runtime(
                &[
                    "ps",
                    "--all",
                    "--no-trunc",
                    "--filter",
                    &filter,
                    "--format",
                    "{{.ID}}",
                ],
                budget,
                OP,
            )?,
            OP,
        )?;
        std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid Compose project ID listing"))?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|id| {
                parse_full_container_id(id).ok_or(Error::InvalidOutput(
                    "Compose inventory returned a partial container ID",
                ))
            })
            .collect()
    }

    pub(super) fn inspect_ids(
        &self,
        ids: &BTreeSet<&str>,
        budget: Budget,
    ) -> Result<Vec<InspectedContainer>, Error> {
        const OP: &str = "inspect Compose containers";
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = vec!["container", "inspect"];
        args.extend(ids.iter().copied());
        let output = checked_output(self.runtime(&args, budget, OP)?, OP)?;
        let mode = if self.is_nerdctl() {
            InspectMode::AllowNerdctlNeverStarted
        } else {
            InspectMode::Standard
        };
        let stdout = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid Compose container inspect output"))?;
        let rows = parse_inspected_containers(stdout, mode)
            .map_err(|_| Error::InvalidOutput("invalid Compose container inspect output"))?;
        if rows.len() != ids.len()
            || rows
                .iter()
                .map(|row| row.id.as_str())
                .collect::<BTreeSet<_>>()
                != *ids
        {
            return Err(Error::InvalidOutput(
                "Compose inspect returned different container IDs",
            ));
        }
        Ok(rows)
    }
}

fn decode(bytes: &[u8]) -> Result<Vec<Row>, Error> {
    let mut rows = Vec::new();
    for value in serde_json::Deserializer::from_slice(bytes).into_iter::<Listing>() {
        match value.map_err(|_| Error::InvalidOutput("invalid Compose container JSON"))? {
            Listing::Array(items) => rows.extend(items),
            Listing::Object(row) => rows.push(row),
            Listing::Empty => {}
        }
    }
    let mut ids = BTreeSet::new();
    for row in &mut rows {
        row.id = parse_full_container_id(&row.id).ok_or(Error::InvalidOutput(
            "Compose inventory returned a partial container ID",
        ))?;
        if row.name.is_empty() || !ids.insert(row.id.clone()) {
            return Err(Error::InvalidOutput(
                "Compose inventory returned an empty name or duplicate ID",
            ));
        }
    }
    Ok(rows)
}
