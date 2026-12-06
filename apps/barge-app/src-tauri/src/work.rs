//! Work projection and safe actions: active remote runs, service runs, and
//! container leases.

use std::collections::HashMap;

use barge::container::{ContainerClass, ContainerEndReason, ContainerOwner};
use barge::run::{MachineEndReason, RunOwner};
use barge::Barge;
use barge_machine::{DaemonClient, MachineLink, Registry, ServicePhase, ServiceStatus};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteRunView {
    pub id: String,
    pub machine: String,
    pub slot: u32,
    pub repo: String,
    pub owner: String,
    pub cwd: Option<String>,
    pub ended: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MachineHoldView {
    pub machine: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServicePortView {
    pub name: String,
    pub port: u16,
    pub address: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceRunView {
    pub id: String,
    pub name: String,
    pub machine: String,
    pub phase: &'static str,
    pub lease_until_unix_ms: u64,
    pub lease_remaining_ms: Option<u64>,
    pub lease_expired: bool,
    pub ports: Vec<ServicePortView>,
    pub active_tunnels: Option<usize>,
    pub forwarded: bool,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceSourceError {
    pub machine: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContainerLeaseView {
    pub id: String,
    pub profile: String,
    pub project: String,
    pub owner: String,
    pub class: &'static str,
    pub ended: Option<&'static str>,
    pub remove_volumes: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkSnapshot {
    pub runs: Vec<RemoteRunView>,
    pub holds: Vec<MachineHoldView>,
    pub services: Vec<ServiceRunView>,
    pub service_errors: Vec<ServiceSourceError>,
    pub containers: Vec<ContainerLeaseView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkSummary {
    pub active_runs: usize,
    pub running_services: usize,
    pub active_containers: usize,
}

fn format_run_owner(owner: &RunOwner) -> String {
    match owner {
        RunOwner::Worktree(id) => format!("worktree {id}"),
        RunOwner::Checkout(path) => path.display().to_string(),
    }
}

fn format_container_owner(owner: &ContainerOwner) -> String {
    match owner {
        ContainerOwner::Worktree(id) => format!("worktree {id}"),
        ContainerOwner::Checkout(path) => path.display().to_string(),
    }
}

fn service_phase_label(phase: ServicePhase) -> &'static str {
    match phase {
        ServicePhase::Starting => "starting",
        ServicePhase::Running => "running",
        ServicePhase::Stopping => "stopping",
        ServicePhase::Finished => "finished",
        ServicePhase::Unknown => "unknown",
    }
}

fn map_service(
    machine: &str,
    status: ServiceStatus,
    urls_by_id: &HashMap<String, Vec<String>>,
) -> ServiceRunView {
    let urls = urls_by_id.get(&status.id).cloned().unwrap_or_default();
    let forwarded = !urls.is_empty() || status.active_tunnels.unwrap_or(0) > 0;
    let name = status.name.unwrap_or_else(|| status.id.clone());
    let ports = status
        .ports
        .into_iter()
        .map(|binding| ServicePortView {
            name: binding.declared.name,
            port: binding.declared.port,
            address: binding.address.map(|addr| addr.to_string()),
        })
        .collect();
    ServiceRunView {
        id: status.id,
        name,
        machine: machine.to_owned(),
        phase: service_phase_label(status.phase),
        lease_until_unix_ms: status.lease_until_unix_ms,
        lease_remaining_ms: status.lease_remaining_ms,
        lease_expired: status.lease_expired,
        ports,
        active_tunnels: status.active_tunnels,
        forwarded,
        urls,
    }
}

/// Read local remote-run leases, operator holds, and container leases.
pub fn read_local(
    barge: &Barge,
) -> barge::Result<(
    Vec<RemoteRunView>,
    Vec<MachineHoldView>,
    Vec<ContainerLeaseView>,
)> {
    let machine_status = barge.machine_status()?;
    let runs = machine_status
        .leases
        .into_iter()
        .map(|lease| RemoteRunView {
            id: lease.id,
            machine: lease.machine,
            slot: lease.slot,
            repo: lease.repo,
            owner: format_run_owner(&lease.owner),
            cwd: lease.cwd,
            ended: lease.ended.map(|reason| match reason {
                MachineEndReason::OwnerEnded => "owner_ended",
                MachineEndReason::HoldReleased => "hold_released",
            }),
        })
        .collect();
    let holds = machine_status
        .holds
        .into_iter()
        .map(|hold| MachineHoldView {
            machine: hold.machine,
            reason: hold.reason,
        })
        .collect();

    let containers = barge
        .container_status()?
        .into_iter()
        .map(|lease| ContainerLeaseView {
            id: lease.id,
            profile: lease.profile,
            project: lease.project,
            owner: format_container_owner(&lease.owner),
            class: match lease.class {
                ContainerClass::Worker => "worker",
                ContainerClass::Interactive => "interactive",
            },
            ended: lease.ended.map(|ending| match ending.reason {
                ContainerEndReason::OwnerEnded => "owner_ended",
                ContainerEndReason::HoldReleased => "hold_released",
            }),
            remove_volumes: lease.ended.is_some_and(|ending| ending.remove_volumes),
        })
        .collect();

    Ok((runs, holds, containers))
}

/// Query every registered machine for its live services in parallel.
pub fn read_services(
    registry: &Registry,
    urls_by_id: &HashMap<String, Vec<String>>,
) -> Result<(Vec<ServiceRunView>, Vec<ServiceSourceError>), String> {
    let machines = registry.list().map_err(|error| error.to_string())?;
    let mut results = Vec::new();
    let mut errors = Vec::new();

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(machines.len());
        for machine in &machines {
            let name = machine.name().to_owned();
            let credentials = registry.credentials(machine.name());
            handles.push((
                name,
                scope.spawn(move || {
                    let credentials = credentials.map_err(|error| error.to_string())?;
                    let link = MachineLink::for_machine(machine, credentials);
                    link.run(DaemonClient::service_list)
                        .map(|reply| reply.value.services)
                        .map_err(|error| error.to_string())
                }),
            ));
        }
        for (machine, handle) in handles {
            match handle.join() {
                Ok(Ok(list)) => {
                    for item in list {
                        results.push(map_service(&machine, item, urls_by_id));
                    }
                }
                Ok(Err(error)) => errors.push(ServiceSourceError { machine, error }),
                Err(_) => errors.push(ServiceSourceError {
                    machine,
                    error: "Service query thread panicked".into(),
                }),
            }
        }
    });

    results.sort_by(|left, right| {
        left.machine
            .cmp(&right.machine)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.id.cmp(&right.id))
    });
    errors.sort_by(|left, right| left.machine.cmp(&right.machine));
    Ok((results, errors))
}

/// Stop a running service on a registered machine.
pub fn stop_service(registry: &Registry, machine: &str, id: &str) -> Result<(), String> {
    let entry = registry.get(machine).map_err(|error| error.to_string())?;
    let credentials = registry
        .credentials(entry.name())
        .map_err(|error| error.to_string())?;
    let link = MachineLink::for_machine(&entry, credentials);
    link.run(|client| client.service_stop(id))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Renew a running service's lease on a registered machine.
pub fn renew_service(registry: &Registry, machine: &str, id: &str) -> Result<(), String> {
    let entry = registry.get(machine).map_err(|error| error.to_string())?;
    let credentials = registry
        .credentials(entry.name())
        .map_err(|error| error.to_string())?;
    let link = MachineLink::for_machine(&entry, credentials);
    link.run(|client| client.service_renew(id, None))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Release a container lease in the local Barge account.
pub fn release_container(account: &Barge, id: &str) -> Result<(), String> {
    account
        .container_return(id)
        .map_err(|error| error.to_string())
}

/// Lightweight summary for the menu bar.
pub fn read_summary(account: &Barge, registry: Option<&Registry>) -> WorkSummary {
    let (active_runs, active_containers) = match read_local(account) {
        Ok((runs, _, containers)) => (
            runs.iter().filter(|run| run.ended.is_none()).count(),
            containers
                .iter()
                .filter(|lease| lease.ended.is_none())
                .count(),
        ),
        Err(_) => (0, 0),
    };
    let running_services = match registry {
        Some(registry) => read_services(registry, &HashMap::new())
            .map(|(services, _)| {
                services
                    .iter()
                    .filter(|service| matches!(service.phase, "starting" | "running"))
                    .count()
            })
            .unwrap_or(0),
        None => 0,
    };
    WorkSummary {
        active_runs,
        running_services,
        active_containers,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use barge::{testing::TempDir, FakeOs, ManualClock};

    use super::*;

    #[test]
    fn empty_account_returns_empty_work_and_creates_no_state() {
        let fixture = TempDir::new("work-empty").unwrap();
        let state = fixture.child("missing");
        let account = Barge::open_read_only_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(0)),
        )
        .unwrap();
        let (runs, holds, containers) = read_local(&account).unwrap();
        assert!(runs.is_empty());
        assert!(holds.is_empty());
        assert!(containers.is_empty());
        assert!(!state.exists());
    }

    #[test]
    fn reads_machine_holds_from_local_account() {
        let fixture = TempDir::new("work-holds").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::new());
        let clock = Arc::new(ManualClock::new(1000));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .machine_hold("linux-pc", Some("maintenance".into()))
            .unwrap();

        let reader = Barge::open_read_only_with(&state, os, clock).unwrap();
        let (runs, holds, containers) = read_local(&reader).unwrap();
        assert!(runs.is_empty());
        assert!(containers.is_empty());
        assert_eq!(holds.len(), 1);
        assert_eq!(holds[0].machine, "linux-pc");
        assert_eq!(holds[0].reason.as_deref(), Some("maintenance"));
    }

    #[test]
    fn map_service_marks_forwarded_when_gateway_url_matches() {
        let status = ServiceStatus {
            schema: barge_machine::SERVICE_STATUS_SCHEMA.into(),
            id: "svc-123".into(),
            name: Some("web".into()),
            phase: ServicePhase::Running,
            lease_until_unix_ms: 9_999_000,
            lease_ttl_s: Some(3600),
            lease_remaining_ms: Some(1_200_000),
            ports: vec![barge_machine::ServiceBinding {
                declared: barge_machine::ServicePort {
                    name: "http".into(),
                    port: 3000,
                },
                address: Some("127.0.0.1:41000".parse().unwrap()),
            }],
            active_tunnels: Some(1),
            lease_expired: false,
            outcome: None,
        };
        let mut urls = HashMap::new();
        urls.insert(
            "svc-123".to_owned(),
            vec!["https://web.linux-pc.test".to_owned()],
        );
        let mapped = map_service("linux-pc", status, &urls);
        assert_eq!(mapped.name, "web");
        assert_eq!(mapped.machine, "linux-pc");
        assert_eq!(mapped.phase, "running");
        assert!(mapped.forwarded);
        assert_eq!(mapped.urls, vec!["https://web.linux-pc.test"]);
        assert_eq!(mapped.ports.len(), 1);
        assert_eq!(mapped.ports[0].address.as_deref(), Some("127.0.0.1:41000"));
    }
}
