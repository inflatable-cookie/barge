//! Host port reservation and container readiness hooks for service commands.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use barge::run::{RunOutcome, RunStage};
use barge_containers::{ContainerSpec, Engine, Invocation, Network, Podman, Running};

use super::{ownership, Service};
use crate::runs::exec::ContainerRun;
use crate::runs::registry::RunHandle;
use crate::runs::transient;
use crate::Clock;

impl Service {
    fn container_ports(&self) -> Vec<u16> {
        self.ports.iter().map(|port| port.port).collect()
    }

    fn reserve_host_ports(&self, env: &mut BTreeMap<String, String>) -> std::io::Result<HostPorts> {
        let mut reservations = Vec::with_capacity(self.ports.len());
        let mut addresses = Vec::with_capacity(self.ports.len());
        for port in &self.ports {
            let (listener, number) = claim_loopback_port()?;
            let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, number);
            env.insert(
                format!("BARGE_PORT_{}", port.name.to_ascii_uppercase()),
                address.port().to_string(),
            );
            reservations.push(listener);
            addresses.push(address);
        }
        if let [address] = addresses.as_slice() {
            env.insert("PORT".to_owned(), address.port().to_string());
        }
        Ok(HostPorts {
            reservations,
            addresses,
        })
    }
}

/// Launch and readiness hooks supplied only for the command phase of a service.
pub(in crate::runs) struct ServiceCommand<'a> {
    service: Option<(&'a Service, &'a RunHandle)>,
    probe: Option<ContainerReadiness>,
    host_ports: Option<HostPorts>,
    addresses: Option<Vec<SocketAddrV4>>,
    host_started: Option<Instant>,
    inspector: Option<ownership::Inspector>,
    /// The status file of a native unit run. Its child is the unit's client, not
    /// the workload, so the workload's group comes from this file instead.
    native_status: Option<PathBuf>,
}

impl<'a> ServiceCommand<'a> {
    pub(in crate::runs) fn new(
        service: Option<(&'a Service, &'a RunHandle)>,
        container: bool,
    ) -> Self {
        let probe = service
            .filter(|_| container)
            .map(|(service, _)| ContainerReadiness::new(service.container_ports()));
        Self {
            service,
            probe,
            host_ports: None,
            addresses: None,
            host_started: None,
            inspector: None,
            native_status: None,
        }
    }

    /// Record the status file a native unit run reports its workload group in.
    pub(in crate::runs) fn native_status(&mut self, path: PathBuf) {
        self.native_status = Some(path);
    }

    pub(in crate::runs) fn container_invocation(
        &self,
        engine: &Podman,
        mut spec: ContainerSpec,
        timeout: Duration,
        input: Option<File>,
    ) -> Result<Invocation, barge_containers::Error> {
        if let Some(probe) = &self.probe {
            spec.network = Network::Default;
            return engine.run_service(&spec, &probe.ports, input);
        }
        match input {
            Some(input) => engine.run_with_input(&spec, timeout, input),
            None => engine.run(&spec, timeout),
        }
    }

    /// Reserve a service's loopback ports and add their variables to `env`.
    /// Ports are released just before the workload spawns.
    pub(in crate::runs) fn prepare_env(
        &mut self,
        env: &mut BTreeMap<String, String>,
    ) -> Result<(), RunOutcome> {
        if let Some((service, _)) = self.service {
            self.host_ports = Some(service.reserve_host_ports(env).map_err(|error| {
                RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!("cannot allocate loopback service ports: {error}"),
                }
            })?);
        }
        Ok(())
    }

    pub(in crate::runs) fn spawn(
        &mut self,
        invocation: Invocation,
        cancelled: &AtomicBool,
        label: &str,
    ) -> Result<Running, RunOutcome> {
        if self.service.is_some() && cancelled.load(Ordering::SeqCst) {
            return Err(RunOutcome::Cancelled);
        }
        self.addresses = self.host_ports.take().map(HostPorts::release);
        let child = invocation
            .spawn()
            .map_err(|error| RunOutcome::Infrastructure {
                stage: RunStage::Running,
                reason: format!("cannot spawn {label:?}: {error}"),
            })?;
        // A native unit's readiness window starts at spawn. The workload's group
        // may never be reported, and the window is what bounds that wait.
        if self.native_status.is_some() && self.addresses.is_some() {
            self.host_started = Some(Instant::now());
        }
        Ok(child)
    }

    pub(in crate::runs) fn started(&mut self, child: &Running) {
        // A native unit's child is the unit's client. Its group is not the
        // workload's, so poll takes the group from the status file instead.
        if self.native_status.is_some() {
            return;
        }
        if let Some((service, _)) = self.service {
            if self.addresses.is_some() {
                let group = child.id();
                service.set_process_group(group);
                self.inspector = Some(ownership::Inspector::new(group));
                self.host_started = Some(Instant::now());
            }
        }
    }

    pub(in crate::runs) fn poll(
        &mut self,
        container: Option<&ContainerRun<'_>>,
        clock: &dyn Clock,
    ) -> Result<(), String> {
        if let Some((service, handle)) = self.service {
            if let Some(reason) = service.broken_reason() {
                return Err(reason);
            }
            if self.inspector.is_none() && self.addresses.is_some() && self.native_status.is_some()
            {
                match self.native_status.as_deref().and_then(read_started_group) {
                    Some(group) => {
                        service.set_process_group(group);
                        self.inspector = Some(ownership::Inspector::new(group));
                    }
                    None if self
                        .host_started
                        .is_some_and(|started| started.elapsed() >= READY_WINDOW) =>
                    {
                        return Err(format!(
                            "the service's process group was not reported within {}s; its listeners cannot be inspected",
                            READY_WINDOW.as_secs()
                        ));
                    }
                    None => {}
                }
            }
            if let (Some(inspector), Some(addresses)) =
                (&mut self.inspector, self.addresses.as_ref())
            {
                let expired = self
                    .host_started
                    .is_some_and(|started| started.elapsed() >= READY_WINDOW);
                let sockets: Vec<_> = addresses
                    .iter()
                    .copied()
                    .map(ownership::Socket::Listener)
                    .collect();
                let mut found = inspector
                    .inspect(&sockets)
                    .map(|(found, _)| found)
                    .unwrap_or_default()
                    .into_iter();
                if host_ready(addresses, expired, |_| found.next().unwrap_or(false))? {
                    service.publish_ready(handle, clock, addresses.clone());
                    self.addresses = None;
                }
            }
        }
        if let (Some(probe), Some(spec), Some((service, handle))) =
            (&mut self.probe, container, self.service)
        {
            if let Some(addresses) = probe.addresses(spec)? {
                service.publish_ready(handle, clock, addresses);
                self.probe = None;
            }
        }
        Ok(())
    }

    pub(in crate::runs) fn poll_interval(&self, batch: Duration) -> Duration {
        self.service.map_or(batch, |_| Duration::from_millis(100))
    }

    pub(in crate::runs) fn startup_failure(
        &self,
        status: std::process::ExitStatus,
    ) -> Option<String> {
        self.addresses
            .as_ref()
            .and_then(|addresses| addresses.first())
            .map(|address| {
                format!(
                    "service exited with {status} before owning listener on port {}; another process may hold it",
                    address.port()
                )
            })
    }

    pub(in crate::runs) fn leader_exited(
        &self,
        container: Option<&ContainerRun<'_>>,
        child: &mut Running,
        outcome: &RunOutcome,
        grace: Duration,
    ) {
        let Some((service, _)) = self.service else {
            return;
        };
        service.close_tunnels();
        if container.is_none()
            && matches!(
                outcome,
                RunOutcome::Exited { .. } | RunOutcome::Signalled { .. }
            )
        {
            // A host service ends with its leader even if a descendant holds its pipes open.
            child.terminate_group(grace);
        }
    }
}

/// How long a service has to report its group and own its listeners.
const READY_WINDOW: Duration = Duration::from_secs(30);

/// The workload's process group, as the exec helper reported it (`started <pid>`).
/// The workload leads its group, so the pid is the group. Any other content,
/// including an exit report, names no group; so do barged's own group and
/// init's, which a run must never target.
fn read_started_group(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let pid: u32 = text.trim().strip_prefix("started ")?.parse().ok()?;
    (pid > 1 && pid != std::process::id()).then_some(pid)
}

fn host_ready(
    addresses: &[SocketAddrV4],
    expired: bool,
    mut owns: impl FnMut(SocketAddrV4) -> bool,
) -> Result<bool, String> {
    match addresses.iter().copied().find(|address| !owns(*address)) {
        None => Ok(true),
        Some(address) if expired => Err(format!(
            "port_taken: service did not own listener on port {}",
            address.port()
        )),
        Some(_) => Ok(false),
    }
}

/// Loopback ports handed to recently started services, with the claim time.
///
/// `reserve_host_ports` picks a port by binding port 0 and releases the
/// socket before the service process binds the same number, so a second
/// service starting in that window can otherwise be handed the freed number
/// when the OS reuses it. Claims stay recorded for [`CLAIM_GRACE`] after the
/// reservation is released, and a new reservation redraws instead of reusing
/// a claimed number, so two services in this process never race for the same
/// port. Entries expire so handed-out ports return to circulation.
static CLAIMED_PORTS: OnceLock<Mutex<HashMap<u16, Instant>>> = OnceLock::new();

/// How long a handed-out service port stays reserved against reuse by another
/// service in this process. A service binds its ports within milliseconds of
/// spawn; the grace only needs to cover that window with margin.
const CLAIM_GRACE: Duration = Duration::from_secs(60);

/// How many times a colliding bind is retried before giving up. A collision
/// needs the OS to hand out the exact just-claimed number, so one retry
/// already succeeds in practice; the bound keeps a pathological allocator
/// from spinning.
const CLAIM_ATTEMPTS: usize = 64;

/// Bind a loopback port no other service in this process was handed recently.
fn claim_loopback_port() -> std::io::Result<(TcpListener, u16)> {
    for _ in 0..CLAIM_ATTEMPTS {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        if claim_port(port, Instant::now()) {
            return Ok((listener, port));
        }
        // Another recent service owns this number: the OS reused the
        // just-freed port, so release it and draw another.
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        "could not claim a fresh loopback service port",
    ))
}

/// Record `port` as handed out, unless another live claim owns it. Expired
/// claims are pruned first so ports return to circulation.
fn claim_port(port: u16, now: Instant) -> bool {
    let mut claimed = claimed_ports()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    claimed.retain(|_, claimed_at| now.duration_since(*claimed_at) < CLAIM_GRACE);
    if claimed.contains_key(&port) {
        return false;
    }
    claimed.insert(port, now);
    true
}

fn claimed_ports() -> &'static Mutex<HashMap<u16, Instant>> {
    CLAIMED_PORTS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct ContainerReadiness {
    ports: Vec<u16>,
    next_probe: Instant,
}

impl ContainerReadiness {
    pub(in crate::runs) fn new(ports: Vec<u16>) -> Self {
        Self {
            ports,
            next_probe: Instant::now(),
        }
    }

    fn addresses(&mut self, spec: &ContainerRun<'_>) -> Result<Option<Vec<SocketAddrV4>>, String> {
        if Instant::now() < self.next_probe {
            return Ok(None);
        }
        let engine = transient::engine(spec.host_env);
        let result = if self.ports.is_empty() {
            Ok(engine
                .container_running(&spec.name)
                .unwrap_or(false)
                .then(Vec::new))
        } else {
            match engine.published_ports(&spec.name) {
                Ok(table) => published_addresses(&table, &self.ports),
                Err(_) => Ok(None),
            }
        };
        self.next_probe = Instant::now() + Duration::from_millis(250);
        result
    }
}

/// A successful Podman lookup must describe every declared TCP port on IPv4
/// loopback. An empty table can occur while the container is starting.
pub(super) fn published_addresses(
    table: &str,
    ports: &[u16],
) -> Result<Option<Vec<SocketAddrV4>>, String> {
    let mut addresses = BTreeMap::new();
    for line in table.lines().filter(|line| !line.trim().is_empty()) {
        let Some((port, address)) = line.split_once(" -> ") else {
            return Err("Podman returned an invalid published port entry".to_owned());
        };
        let port = port
            .strip_suffix("/tcp")
            .and_then(|port| port.parse::<u16>().ok());
        let address = address
            .trim()
            .parse::<SocketAddrV4>()
            .ok()
            .filter(|addr| *addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0);
        match (port, address) {
            (Some(port), Some(address))
                if ports.contains(&port) && !addresses.contains_key(&port) =>
            {
                addresses.insert(port, address);
            }
            _ => {
                return Err("Podman returned an unexpected or non-loopback port mapping".to_owned())
            }
        }
    }
    Ok(ports
        .iter()
        .map(|port| addresses.get(port).copied())
        .collect())
}

struct HostPorts {
    reservations: Vec<TcpListener>,
    addresses: Vec<SocketAddrV4>,
}

impl HostPorts {
    /// Transfer the selected ports to the workload immediately before spawn.
    fn release(self) -> Vec<SocketAddrV4> {
        drop(self.reservations);
        self.addresses
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge_machine::ServicePort;

    fn service(id: &str) -> Service {
        Service::new(
            id.to_owned(),
            None,
            vec![
                ServicePort {
                    name: "http".to_owned(),
                    port: 4173,
                },
                ServicePort {
                    name: "idle".to_owned(),
                    port: 4174,
                },
            ],
            &crate::SystemClock,
            Duration::from_secs(60),
            1,
        )
        .unwrap()
    }

    fn reserved_ports(host: &HostPorts) -> Vec<u16> {
        host.addresses.iter().map(SocketAddrV4::port).collect()
    }

    #[test]
    fn readiness_requires_every_listener_to_be_owned() {
        let first = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 10001);
        let second = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 10002);
        assert_eq!(host_ready(&[first, second], false, |_| true), Ok(true));
        assert_eq!(
            host_ready(&[first, second], false, |address| address == first),
            Ok(false)
        );
        let error = host_ready(&[first], true, |_| false).unwrap_err();
        assert!(error.contains("port_taken") && error.contains("10001"));
    }

    #[test]
    fn live_claims_block_reuse_and_expire() {
        let now = Instant::now();
        // A fixed discard port can never come from a real bind, so this
        // exercises only the registry with no allocator involved.
        assert!(claim_port(9, now));
        assert!(!claim_port(9, now));
        assert!(claim_port(9, now + CLAIM_GRACE));
    }

    #[test]
    fn a_released_reservation_is_not_handed_out_again() {
        let first = service("first");
        let mut env = BTreeMap::new();
        let reserved = first.reserve_host_ports(&mut env).unwrap();
        let first_ports = reserved_ports(&reserved);
        // Release, as spawn does just before the service process binds them.
        drop(reserved);

        let second = service("second");
        let mut env = BTreeMap::new();
        let reserved = second.reserve_host_ports(&mut env).unwrap();
        let second_ports = reserved_ports(&reserved);
        assert!(
            first_ports.iter().all(|port| !second_ports.contains(port)),
            "second reservation reused a released port: {first_ports:?} vs {second_ports:?}"
        );
    }

    #[test]
    fn the_workload_group_is_read_only_from_a_started_report() {
        let temp = barge::testing::TempDir::new("service-started-group").expect("temp dir");
        let status = temp.child("status");
        let read = |text: &str| {
            fs::write(&status, text).expect("status");
            read_started_group(&status)
        };
        assert_eq!(read("started 4242\n"), Some(4242));
        assert_eq!(read("exit 0\n"), None, "an exit report names no group");
        assert_eq!(read("signal 9\n"), None);
        assert_eq!(read("started 1\n"), None, "init's group is never targeted");
        assert_eq!(read("started 0\n"), None);
        assert_eq!(read("started nope\n"), None);
        assert_eq!(read(&format!("started {}\n", std::process::id())), None);
        assert_eq!(
            read_started_group(&temp.child("absent")),
            None,
            "a missing status file names no group"
        );
    }

    /// A native unit's readiness window starts at spawn. When the workload's group
    /// is never reported, the window expires and the run fails, so the unit is reaped
    /// instead of staying Starting for as long as its lease is renewed.
    #[test]
    fn a_native_service_whose_group_is_never_reported_fails_when_the_window_expires() {
        let handle = RunHandle::new("digest".to_owned(), Some((0, service("unreported"))));
        let service = handle.service().expect("service");
        let temp = barge::testing::TempDir::new("service-unreported-group").expect("temp dir");
        let mut command = ServiceCommand::new(Some((service, &handle)), false);
        command.native_status(temp.child("never-written"));
        command
            .prepare_env(&mut BTreeMap::new())
            .expect("reserve ports");
        let mut sleep = std::process::Command::new("/bin/sleep");
        sleep.arg("30");
        let invocation = Invocation::new(sleep, "sleep", Duration::from_secs(60));
        let mut child = command
            .spawn(invocation, &AtomicBool::new(false), "sleep")
            .expect("spawn");

        assert!(
            command.host_started.is_some(),
            "the readiness window starts at spawn"
        );
        assert_eq!(command.poll(None, &crate::SystemClock), Ok(()));
        command.host_started = Some(Instant::now() - READY_WINDOW);
        let error = command
            .poll(None, &crate::SystemClock)
            .expect_err("an unreported group must fail once the window expires");
        assert!(error.contains("was not reported"), "{error}");
        child.kill_group();
    }

    /// A group reported within the window is taken, and the service is not failed.
    #[test]
    fn a_reported_group_within_the_window_is_accepted() {
        let handle = RunHandle::new("digest".to_owned(), Some((0, service("reported"))));
        let service = handle.service().expect("service");
        let temp = barge::testing::TempDir::new("service-reported-group").expect("temp dir");
        let status = temp.child("status");
        let mut command = ServiceCommand::new(Some((service, &handle)), false);
        command.native_status(status.clone());
        command
            .prepare_env(&mut BTreeMap::new())
            .expect("reserve ports");
        let mut sleep = std::process::Command::new("/bin/sleep");
        sleep.arg("30");
        let invocation = Invocation::new(sleep, "sleep", Duration::from_secs(60));
        let mut child = command
            .spawn(invocation, &AtomicBool::new(false), "sleep")
            .expect("spawn");
        fs::write(&status, format!("started {}\n", std::process::id() + 1)).expect("report");
        assert_eq!(
            command.poll(None, &crate::SystemClock),
            Ok(()),
            "a valid report within the window is taken"
        );
        assert!(command.inspector.is_some());
        child.kill_group();
    }
}
