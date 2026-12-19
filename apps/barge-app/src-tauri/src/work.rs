//! Work projection and safe actions: active remote runs, service runs, and
//! container leases.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use barge::container::{ContainerClass, ContainerEndReason, ContainerLiveness, ContainerOwner};
use barge::run::{MachineEndReason, RunOwner};
use barge::Barge;
pub use barge_containers::leases::{
    release_container_with_options, undetermined_release_preview, ReleaseOptions, StackContainers,
    UndeterminedReleasePreview,
};
#[cfg(test)]
pub(crate) use barge_containers::leases::{
    release_container_with_runtime, teardown_compose_project,
};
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
    /// `"forwarded"`, `"not_forwarded"`, or `"unknown"` when the gateway probe failed.
    pub forward_state: &'static str,
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceSourceError {
    pub machine: String,
    pub error: String,
}

/// What an undetermined lease's release would tear down, shown before the
/// operator confirms it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContainerReleasePreview {
    pub id: String,
    pub project: String,
    pub profile: String,
    pub owner: String,
    pub reason: String,
    pub containers: Vec<String>,
    pub containers_unavailable: Option<String>,
}

impl From<UndeterminedReleasePreview> for ContainerReleasePreview {
    fn from(preview: UndeterminedReleasePreview) -> Self {
        let (containers, containers_unavailable) = match preview.stack {
            StackContainers::Listed(names) => (names, None),
            StackContainers::Unavailable(reason) => (Vec::new(), Some(reason)),
        };
        Self {
            id: preview.id,
            project: preview.project,
            profile: preview.profile,
            owner: preview.owner,
            reason: preview.reason,
            containers,
            containers_unavailable,
        }
    }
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
    pub liveness: &'static str,
    pub undetermined_reason: Option<String>,
    pub held: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkSnapshot {
    pub runs: Vec<RemoteRunView>,
    pub holds: Vec<MachineHoldView>,
    pub services: Vec<ServiceRunView>,
    pub service_errors: Vec<ServiceSourceError>,
    pub registry_error: Option<String>,
    pub gateway_error: Option<String>,
    pub containers: Vec<ContainerLeaseView>,
}

/// What the tray poller last observed for the Work area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkMenuState {
    Checking,
    Ready {
        active_runs: usize,
        running_services: usize,
        active_containers: usize,
        partial_error: Option<String>,
        lease_deadlines_ms: Vec<u64>,
    },
    Unavailable(String),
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
    gateway_failed: bool,
) -> ServiceRunView {
    let urls = urls_by_id.get(&status.id).cloned().unwrap_or_default();
    let forward_state = if !urls.is_empty() || status.active_tunnels.unwrap_or(0) > 0 {
        "forwarded"
    } else if gateway_failed {
        "unknown"
    } else {
        "not_forwarded"
    };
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
        forward_state,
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
            liveness: match lease.liveness {
                ContainerLiveness::Live => "live",
                ContainerLiveness::Ended => "ended",
                ContainerLiveness::Undetermined => "undetermined",
            },
            undetermined_reason: lease.undetermined_reason,
            held: lease.held,
        })
        .collect();

    Ok((runs, holds, containers))
}

/// Query every registered machine for its live services in parallel.
pub fn read_services(
    registry: &Registry,
    urls_by_id: &HashMap<String, Vec<String>>,
    gateway_failed: bool,
    skip: &HashSet<String>,
) -> Result<(Vec<ServiceRunView>, Vec<ServiceSourceError>), String> {
    let machines = registry.list().map_err(|error| error.to_string())?;
    let mut results = Vec::new();
    let mut errors = Vec::new();

    let deadline = std::time::Instant::now() + Duration::from_millis(800);
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut pending = HashSet::new();
    for machine in machines {
        let name = machine.name().to_owned();
        if skip.contains(&name) {
            errors.push(ServiceSourceError {
                machine: name,
                error: "Not checked (machine asleep or offline)".into(),
            });
            continue;
        }
        pending.insert(name.clone());
        let sender = sender.clone();
        let registry = registry.clone();
        std::thread::spawn(move || {
            let result = registry
                .credentials(machine.name())
                .map_err(|error| error.to_string())
                .and_then(|credentials| {
                    MachineLink::for_machine(&machine, credentials)
                        .run(DaemonClient::service_list)
                        .map(|reply| reply.value.services)
                        .map_err(|error| error.to_string())
                });
            let _ = sender.send((name, result));
        });
    }
    drop(sender);
    while !pending.is_empty() {
        match receiver.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok((machine, result)) => {
                pending.remove(&machine);
                match result {
                    Ok(list) => results.extend(
                        list.into_iter()
                            .map(|item| map_service(&machine, item, urls_by_id, gateway_failed)),
                    ),
                    Err(error) => errors.push(ServiceSourceError { machine, error }),
                }
            }
            Err(_) => break,
        }
    }
    errors.extend(pending.into_iter().map(|machine| ServiceSourceError {
        machine,
        error: "Not checked (deadline exceeded)".into(),
    }));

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

/// Lightweight work state for the menu bar, preserving errors instead of
/// reporting a false idle state.
pub fn read_menu_state(
    account: Result<&Barge, String>,
    registry: Result<&Registry, String>,
    skip: &HashSet<String>,
) -> WorkMenuState {
    let account = match account {
        Ok(account) => account,
        Err(error) => return WorkMenuState::Unavailable(error),
    };
    let (runs, _, containers) = match read_local(account) {
        Ok(local) => local,
        Err(error) => return WorkMenuState::Unavailable(error.to_string()),
    };
    let active_runs = runs.iter().filter(|run| run.ended.is_none()).count();
    let active_containers = containers
        .iter()
        .filter(|lease| lease.ended.is_none())
        .count();

    let (running_services, partial_error, lease_deadlines_ms) = match registry {
        Ok(registry) => match read_services(registry, &HashMap::new(), false, skip) {
            Ok((services, errors)) => {
                let count = services
                    .iter()
                    .filter(|service| matches!(service.phase, "starting" | "running"))
                    .count();
                let partial = if errors.is_empty() {
                    None
                } else {
                    let names = errors
                        .iter()
                        .map(|item| item.machine.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    Some(format!("Services not checked on {names}"))
                };
                let received_at = crate::machines::now_ms();
                let deadlines = services
                    .iter()
                    .filter(|service| matches!(service.phase, "starting" | "running"))
                    .map(|service| {
                        if service.lease_expired {
                            0
                        } else {
                            service
                                .lease_remaining_ms
                                .map_or(service.lease_until_unix_ms, |remaining| {
                                    received_at.saturating_add(remaining)
                                })
                        }
                    })
                    .collect();
                (count, partial, deadlines)
            }
            Err(error) => (0, Some(error), Vec::new()),
        },
        Err(error) => (0, Some(error), Vec::new()),
    };

    WorkMenuState::Ready {
        active_runs,
        running_services,
        active_containers,
        partial_error,
        lease_deadlines_ms,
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
    fn map_service_marks_forwarded_or_unknown_on_gateway_failure() {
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
            active_tunnels: Some(0),
            lease_expired: false,
            outcome: None,
        };
        let mut urls = HashMap::new();
        urls.insert(
            "svc-123".to_owned(),
            vec!["https://web.linux-pc.test".to_owned()],
        );
        let forwarded = map_service("linux-pc", status.clone(), &urls, false);
        assert_eq!(forwarded.forward_state, "forwarded");
        assert_eq!(forwarded.urls, vec!["https://web.linux-pc.test"]);

        let unknown = map_service("linux-pc", status.clone(), &HashMap::new(), true);
        assert_eq!(unknown.forward_state, "unknown");

        let not_forwarded = map_service("linux-pc", status, &HashMap::new(), false);
        assert_eq!(not_forwarded.forward_state, "not_forwarded");
    }

    #[test]
    fn read_menu_state_preserves_account_and_registry_errors() {
        assert_eq!(
            read_menu_state(
                Err("account locked".into()),
                Err("reg failed".into()),
                &HashSet::new()
            ),
            WorkMenuState::Unavailable("account locked".into())
        );

        let fixture = TempDir::new("work-menu-reg-err").unwrap();
        let state = fixture.child("missing");
        let account = Barge::open_read_only_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(0)),
        )
        .unwrap();
        assert_eq!(
            read_menu_state(
                Ok(&account),
                Err("registry unreadable".into()),
                &HashSet::new()
            ),
            WorkMenuState::Ready {
                active_runs: 0,
                running_services: 0,
                active_containers: 0,
                partial_error: Some("registry unreadable".into()),
                lease_deadlines_ms: Vec::new(),
            }
        );
    }

    #[test]
    fn container_release_preview_carries_either_the_stack_or_why_it_is_unlisted() {
        let preview = |stack| UndeterminedReleasePreview {
            id: "ctr-1".to_owned(),
            project: "app".to_owned(),
            profile: "colima".to_owned(),
            owner: "/home/kit/app".to_owned(),
            reason: "the checkout's parent folder is missing".to_owned(),
            stack,
        };
        let listed = ContainerReleasePreview::from(preview(StackContainers::Listed(vec![
            "app-web-1".to_owned(),
        ])));
        assert_eq!(listed.containers, vec!["app-web-1".to_owned()]);
        assert_eq!(listed.containers_unavailable, None);

        let unlisted = ContainerReleasePreview::from(preview(StackContainers::Unavailable(
            "engine busy".to_owned(),
        )));
        assert!(unlisted.containers.is_empty());
        assert_eq!(
            unlisted.containers_unavailable.as_deref(),
            Some("engine busy")
        );
    }
}
