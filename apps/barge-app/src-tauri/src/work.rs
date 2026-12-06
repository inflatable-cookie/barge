//! Work projection and safe actions: active remote runs, service runs, and
//! container leases.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use barge::container::{ContainerClass, ContainerEndReason, ContainerOwner};
use barge::run::{MachineEndReason, RunOwner};
use barge::Barge;
use barge_containers::colima::Colima;
use barge_containers::compose::{Compose, ComposeSpec, PsScope};
use barge_containers::leases::{
    acquire_profile_sweep_lock, default_sweep_lock_dir, LeaseError, LeaseRuntime,
    ObservedContainer, SweepLockMode, TeardownFailure, TeardownOutcome,
};
use barge_containers::Nerdctl;
use barge_machine::{DaemonClient, MachineLink, Registry, ServicePhase, ServiceStatus};
use serde::Serialize;

const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_GRACE_SECS: u32 = 10;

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

/// Colima-backed container runtime used by the desktop app to coordinate
/// stack teardown before returning an ended container lease.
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

    fn list_containers(&self, _profile: &str) -> Result<Vec<ObservedContainer>, LeaseError> {
        Ok(Vec::new())
    }

    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError> {
        let nerdctl = Nerdctl::colima(host_colima()?, profile)
            .map_err(|error| LeaseError::runtime(error.to_string()))?;
        let compose = Compose::new(ComposeSpec::new(nerdctl, project, Vec::new()))
            .map_err(|error| LeaseError::runtime(error.to_string()))?;
        teardown_compose_project(&compose, remove_volumes)
    }
}

/// Tear down a Compose project's containers and (when requested) its
/// project-owned volumes, then re-verify that no owned containers or volumes
/// remain.
pub(crate) fn teardown_compose_project(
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

/// Tear down an ended container lease's stack under the per-profile sweep lock,
/// following its recorded `remove_volumes` policy, and return the reservation
/// only when teardown completes cleanly.
///
/// Active leases, stopped profiles, and failed teardowns all keep the
/// reservation intact so capacity is never reassigned while containers remain.
pub fn release_container_with_runtime(
    account: &Barge,
    runtime: &dyn LeaseRuntime,
    lock_dir: &Path,
    id: &str,
) -> Result<(), String> {
    let initial = account
        .container_status()
        .map_err(|error| error.to_string())?;
    let Some(found) = initial.into_iter().find(|entry| entry.id == id) else {
        return Err(format!("Container lease {id} was not found"));
    };
    if found.ended.is_none() {
        return Err(format!(
            "Cannot release active container lease {id}: the owning stack is still running. Stop the consumer first."
        ));
    }

    let _lock = acquire_profile_sweep_lock(lock_dir, &found.profile, SweepLockMode::Blocking)
        .map_err(|error| error.to_string())?;

    // Re-read under the profile sweep lock so a concurrent sweeper's cleanup
    // or a returning consumer's lease renewal is observed before tearing down.
    let current = account
        .container_status()
        .map_err(|error| error.to_string())?;
    let Some(lease) = current.iter().find(|entry| entry.id == id).cloned() else {
        if current
            .iter()
            .any(|entry| entry.profile == found.profile && entry.project == found.project)
        {
            return Err(format!(
                "Container lease {id} was renewed by its owner and is now active"
            ));
        }
        return Ok(());
    };
    let Some(ending) = lease.ended else {
        return Err(format!(
            "Cannot release active container lease {id}: the owning stack is still running. Stop the consumer first."
        ));
    };

    let running = runtime
        .running_profiles()
        .map_err(|error| format!("Could not check running container profiles: {error}"))?;
    if !running.iter().any(|profile| profile == &lease.profile) {
        return Err(format!(
            "Cannot release container lease {id}: profile {} is not running, so its stack cannot be verified or torn down",
            lease.profile
        ));
    }

    let outcome = runtime
        .teardown_project(&lease.profile, &lease.project, ending.remove_volumes)
        .map_err(|error| {
            format!(
                "Could not tear down stack {} / {} (reservation kept): {error}",
                lease.profile, lease.project
            )
        })?;
    if !outcome.is_ok() {
        return Err(format!(
            "Could not tear down stack {} / {} (reservation kept): {}",
            lease.profile,
            lease.project,
            outcome.failure_summary()
        ));
    }

    account
        .container_return(id)
        .map_err(|error| error.to_string())
}

/// Release an ended container lease using the host Colima runtime.
pub fn release_container(account: &Barge, id: &str) -> Result<(), String> {
    let lock_dir = default_sweep_lock_dir(account.state_dir());
    release_container_with_runtime(account, &ColimaLeaseRuntime, &lock_dir, id)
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
}
