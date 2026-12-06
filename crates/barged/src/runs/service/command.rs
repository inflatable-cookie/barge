//! Host port reservation and container readiness hooks for service commands.

use std::collections::BTreeMap;
use std::fs::File;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use barge::run::{RunOutcome, RunStage};
use barge_containers::{ContainerSpec, Engine, Invocation, Network, Podman, Running};

use super::Service;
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
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_addr()?.port());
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
        }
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

    pub(in crate::runs) fn prepare_host(
        &mut self,
        command: &mut Command,
    ) -> Result<(), RunOutcome> {
        if let Some((service, _)) = self.service {
            let mut env = BTreeMap::new();
            self.host_ports = Some(service.reserve_host_ports(&mut env).map_err(|error| {
                RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!("cannot allocate loopback service ports: {error}"),
                }
            })?);
            command.envs(env);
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
        invocation
            .spawn()
            .map_err(|error| RunOutcome::Infrastructure {
                stage: RunStage::Running,
                reason: format!("cannot spawn {label:?}: {error}"),
            })
    }

    pub(in crate::runs) fn started(&mut self, clock: &dyn Clock) {
        if let (Some((service, handle)), Some(addresses)) = (self.service, self.addresses.take()) {
            service.publish_ready(handle, clock, addresses);
        }
    }

    pub(in crate::runs) fn poll(
        &mut self,
        container: Option<&ContainerRun<'_>>,
        clock: &dyn Clock,
    ) -> Result<(), String> {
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
