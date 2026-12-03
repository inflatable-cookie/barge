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
    /// Read container rows from the project's Compose model, or query the
    /// engine by project label when no files were supplied.
    pub fn ps(&self, scope: PsScope, timeout: Duration) -> Result<Vec<ComposeContainer>, Error> {
        const OP: &str = "compose ps";
        let budget = Budget::new(timeout, OP)?;
        if self.spec.files.is_empty() {
            return self.ps_by_project(scope, budget);
        }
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

    fn ps_by_project(
        &self,
        scope: PsScope,
        budget: Budget<'_>,
    ) -> Result<Vec<ComposeContainer>, Error> {
        let ids = self.list_project_ids(scope, budget)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = ids.iter().map(String::as_str).collect();
        let output = self.inspect_output(&ids, budget)?;
        let rows = self.decode_inspect(&output, &ids, false)?;
        let network: Vec<InspectNetwork> = serde_json::from_slice(&output)
            .map_err(|_| Error::InvalidOutput("invalid Compose inspect ports"))?;
        rows.into_iter()
            .zip(network)
            .map(|(row, network)| {
                if row.labels.get(COMPOSE_PROJECT_LABEL) != Some(&self.spec.project) {
                    return Err(Error::InvalidOutput(
                        "Compose inventory returned a foreign project",
                    ));
                }
                let service = row
                    .service
                    .ok_or(Error::InvalidOutput("Compose container service is missing"))?;
                // nerdctl 2.3.1 reports an empty status for never-started containers.
                let mut state: ContainerStatus = if row.status.is_empty() {
                    "created".into()
                } else {
                    row.status.into()
                };
                state.health = row.health;
                Ok(ComposeContainer {
                    id: row.id,
                    name: row.name,
                    service,
                    state,
                    labels: row.labels,
                    ports: network.ports()?,
                })
            })
            .collect()
    }

    pub(super) fn project_ids(&self, budget: Budget<'_>) -> Result<BTreeSet<String>, Error> {
        self.list_project_ids(PsScope::All, budget)
    }

    fn list_project_ids(
        &self,
        scope: PsScope,
        budget: Budget<'_>,
    ) -> Result<BTreeSet<String>, Error> {
        const OP: &str = "list Compose project IDs";
        let filter = format!("label={COMPOSE_PROJECT_LABEL}={}", self.spec.project);
        let mut args = vec!["ps"];
        if scope == PsScope::All {
            args.push("--all");
        }
        args.extend(["--no-trunc", "--filter", &filter, "--format", "{{.ID}}"]);
        let output = budget.checked_output(self.runtime(&args, budget, OP)?, OP)?;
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
        budget: Budget<'_>,
    ) -> Result<Vec<InspectedContainer>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.decode_inspect(&self.inspect_output(ids, budget)?, ids, false)
    }

    pub(super) fn inspect_one_allow_empty(
        &self,
        id: &str,
        budget: Budget<'_>,
    ) -> Result<Option<InspectedContainer>, Error> {
        let ids = BTreeSet::from([id]);
        let output = self.inspect_output(&ids, budget)?;
        let mut rows = self.decode_inspect(&output, &ids, true)?;
        Ok(rows.pop())
    }

    fn inspect_output(&self, ids: &BTreeSet<&str>, budget: Budget<'_>) -> Result<Vec<u8>, Error> {
        const OP: &str = "inspect Compose containers";
        let mut args = vec!["container", "inspect"];
        args.extend(ids.iter().copied());
        Ok(budget
            .checked_output(self.runtime(&args, budget, OP)?, OP)?
            .stdout)
    }

    fn decode_inspect(
        &self,
        bytes: &[u8],
        ids: &BTreeSet<&str>,
        allow_empty: bool,
    ) -> Result<Vec<InspectedContainer>, Error> {
        let mode = if self.is_nerdctl() {
            InspectMode::AllowNerdctlNeverStarted
        } else {
            InspectMode::Standard
        };
        let stdout = std::str::from_utf8(bytes)
            .map_err(|_| Error::InvalidOutput("invalid Compose container inspect output"))?;
        let rows = parse_inspected_containers(stdout, mode)
            .map_err(|_| Error::InvalidOutput("invalid Compose container inspect output"))?;
        if allow_empty && rows.is_empty() {
            return Ok(rows);
        }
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

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectNetwork {
    network_settings: Option<InspectNetworkSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectNetworkSettings {
    ports: Option<BTreeMap<String, Option<Vec<HostBinding>>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HostBinding {
    #[serde(rename = "HostIp", alias = "HostIP")]
    host_ip: String,
    host_port: String,
}

impl InspectNetwork {
    fn ports(self) -> Result<Vec<ComposePort>, Error> {
        let mut ports = Vec::new();
        for (key, bindings) in self
            .network_settings
            .and_then(|settings| settings.ports)
            .unwrap_or_default()
        {
            let invalid = Error::InvalidOutput("invalid Compose inspect port");
            let (port, protocol) = key.split_once('/').ok_or(invalid)?;
            let container_port = port
                .parse()
                .map_err(|_| Error::InvalidOutput("invalid Compose inspect container port"))?;
            let bindings = bindings.unwrap_or_default();
            if bindings.is_empty() {
                ports.push(ComposePort {
                    host_address: String::new(),
                    container_port,
                    host_port: 0,
                    protocol: protocol.into(),
                });
            }
            for binding in bindings {
                let host_port = binding
                    .host_port
                    .parse()
                    .map_err(|_| Error::InvalidOutput("invalid Compose inspect host port"))?;
                ports.push(ComposePort {
                    host_address: binding.host_ip,
                    container_port,
                    host_port,
                    protocol: protocol.into(),
                });
            }
        }
        Ok(ports)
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
