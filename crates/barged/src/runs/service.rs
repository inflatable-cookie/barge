//! Lease and port lifecycle for a service using the ordinary run executor.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use barge::run::{RunMode, RunOutcome, RunStage};
use barge_machine::{
    base64, RunStreamEventKind, ServiceBinding, ServiceList, ServiceLog, ServicePhase, ServicePort,
    ServiceStart, ServiceStatus, SERVICE_LIST_SCHEMA, SERVICE_LOG_SCHEMA, SERVICE_STATUS_SCHEMA,
};

use super::exec::ContainerRun;
use super::logs::{LogChunk, LogWriter};
use super::registry::RunHandle;
use super::{lock, validate_request_id, RunError, RunManager};
use crate::config::DEFAULT_SERVICE_TTL_S;
use crate::Clock;

const LEASE_POLL: Duration = Duration::from_millis(100);
const MAX_PORTS: usize = 32;

pub(super) type SharedLog = Arc<Mutex<Option<LogWriter>>>;

pub(super) struct Service {
    id: String,
    // Immutable declarations used to configure the command before it launches.
    ports: Vec<ServicePort>,
    lease: Mutex<Lease>,
    changed: Condvar,
    pub(super) log: SharedLog,
}

struct Lease {
    deadline: Instant,
    until_unix_ms: u64,
    phase: ServicePhase,
    addresses: Vec<SocketAddrV4>,
    expired: bool,
}

impl Service {
    pub(super) fn new(
        id: String,
        ports: Vec<ServicePort>,
        now: &dyn Clock,
        ttl: Duration,
    ) -> Result<Self, RunError> {
        Ok(Self {
            id,
            ports,
            lease: Mutex::new(Lease {
                deadline: lease_deadline(now.now_monotonic(), ttl)?,
                until_unix_ms: lease_timestamp(now, ttl),
                phase: ServicePhase::Starting,
                addresses: Vec::new(),
                expired: false,
            }),
            changed: Condvar::new(),
            log: Arc::default(),
        })
    }

    pub(super) fn status(&self, outcome: Option<RunOutcome>) -> ServiceStatus {
        let lease = lock(&self.lease);
        ServiceStatus {
            schema: SERVICE_STATUS_SCHEMA.to_owned(),
            id: self.id.clone(),
            phase: if outcome.is_some() {
                ServicePhase::Finished
            } else {
                lease.phase
            },
            lease_until_unix_ms: lease.until_unix_ms,
            ports: self
                .ports
                .iter()
                .enumerate()
                .map(|(index, declared)| ServiceBinding {
                    declared: declared.clone(),
                    address: lease.addresses.get(index).copied(),
                })
                .collect(),
            lease_expired: lease.expired,
            outcome,
        }
    }

    fn renew(&self, now: &dyn Clock, ttl: Duration) -> Result<(), RunError> {
        let mut lease = lock(&self.lease);
        let instant = now.now_monotonic();
        if !matches!(lease.phase, ServicePhase::Starting | ServicePhase::Running)
            || instant >= lease.deadline
        {
            return Err(RunError::Conflict {
                code: "service_ended",
                message: format!("service {:?} is stopping or has ended", self.id),
            });
        }
        lease.deadline = lease_deadline(instant, ttl)?;
        lease.until_unix_ms = lease_timestamp(now, ttl);
        self.changed.notify_all();
        Ok(())
    }

    pub(super) fn stopping(&self) {
        let mut lease = lock(&self.lease);
        if matches!(lease.phase, ServicePhase::Starting | ServicePhase::Running) {
            lease.phase = ServicePhase::Stopping;
        }
        self.changed.notify_all();
    }

    pub(super) fn finished(&self) {
        lock(&self.lease).phase = ServicePhase::Finished;
        self.changed.notify_all();
    }

    pub(super) fn watch_lease(&self, handle: &RunHandle, clock: &dyn Clock) {
        let mut lease = lock(&self.lease);
        while matches!(lease.phase, ServicePhase::Starting | ServicePhase::Running) {
            let remaining = lease
                .deadline
                .saturating_duration_since(clock.now_monotonic());
            if remaining.is_zero() {
                lease.expired = true;
                lease.phase = ServicePhase::Stopping;
                drop(lease);
                handle.cancel();
                return;
            }
            // Observe injected monotonic clocks even if no client is renewing.
            let wait = if clock.uses_realtime_run_watchdog() {
                remaining
            } else {
                remaining.min(LEASE_POLL)
            };
            (lease, _) = self
                .changed
                .wait_timeout(lease, wait)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(super) fn publish_ready(
        &self,
        handle: &RunHandle,
        clock: &dyn Clock,
        addresses: Vec<SocketAddrV4>,
    ) {
        let mut lease = lock(&self.lease);
        if lease.phase == ServicePhase::Starting && clock.now_monotonic() < lease.deadline {
            lease.phase = ServicePhase::Running;
            lease.addresses = addresses;
            handle.push_event(
                clock.now_unix_ms(),
                RunStreamEventKind::Stage {
                    stage: RunStage::Running,
                },
            );
        }
    }

    pub(super) fn container_ports(&self) -> Vec<u16> {
        self.ports.iter().map(|port| port.port).collect()
    }

    pub(super) fn reserve_host_ports(
        &self,
        env: &mut BTreeMap<String, String>,
    ) -> std::io::Result<HostPorts> {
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

pub(super) struct ContainerReadiness {
    ports: Vec<u16>,
    next_probe: Instant,
}

impl ContainerReadiness {
    pub(super) fn new(ports: Vec<u16>) -> Self {
        Self {
            ports,
            next_probe: Instant::now(),
        }
    }

    pub(super) fn addresses(
        &mut self,
        spec: &ContainerRun<'_>,
    ) -> Result<Option<Vec<SocketAddrV4>>, String> {
        if Instant::now() < self.next_probe {
            return Ok(None);
        }
        let engine = super::transient::engine(spec.host_env);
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

pub(super) struct HostPorts {
    reservations: Vec<TcpListener>,
    addresses: Vec<SocketAddrV4>,
}

impl HostPorts {
    /// Transfer the selected ports to the workload immediately before spawn.
    pub(super) fn release(self) -> Vec<SocketAddrV4> {
        drop(self.reservations);
        self.addresses
    }
}

fn lease_deadline(now: Instant, ttl: Duration) -> Result<Instant, RunError> {
    now.checked_add(ttl).ok_or_else(|| {
        RunError::BadRequest("service TTL is too large for the daemon clock".to_owned())
    })
}

fn lease_timestamp(clock: &dyn Clock, ttl: Duration) -> u64 {
    clock
        .now_unix_ms()
        .saturating_add(ttl.as_secs().saturating_mul(1000))
}

fn validate_ports(ports: &[ServicePort]) -> Result<(), RunError> {
    if ports.len() > MAX_PORTS {
        return Err(RunError::BadRequest(format!(
            "a service may declare at most {MAX_PORTS} ports"
        )));
    }
    let mut names = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    for ServicePort { name, port } in ports {
        if name.is_empty()
            || name.len() > 32
            || !name.as_bytes()[0].is_ascii_alphabetic()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(RunError::BadRequest(format!("invalid service port name {name:?}: expected an ASCII letter followed by up to 31 letters, digits or underscores")));
        }
        if !names.insert(name.to_ascii_uppercase()) || *port == 0 || !numbers.insert(*port) {
            return Err(RunError::BadRequest(format!(
                "service port {name:?} must have a unique name and a unique nonzero port"
            )));
        }
    }
    Ok(())
}

impl RunManager {
    pub(crate) fn start_service(
        self: &Arc<Self>,
        request: ServiceStart,
    ) -> Result<ServiceStatus, RunError> {
        self.require_enabled()?;
        let digest = request.request_digest();
        let ServiceStart {
            run, ttl_s, ports, ..
        } = request;
        if self.max_services == 0 {
            return Err(RunError::Conflict {
                code: "services_disabled",
                message: "runs.max_services is zero".to_owned(),
            });
        }
        if run.schema != barge_machine::RUN_START_REQUEST_SCHEMA || run.version.is_legacy() {
            return Err(RunError::BadRequest(
                "services require a version 2 run request".to_owned(),
            ));
        }
        if run.command_offline || !run.outputs.is_empty() || run.outputs_max_bytes.is_some() {
            return Err(RunError::BadRequest(
                "services require networking and do not collect declared outputs".to_owned(),
            ));
        }
        if run.image.is_none() && self.image.is_none() && self.mode() != Some(RunMode::Workstation)
        {
            return Err(RunError::Conflict {
                code: "refused",
                message: "services require a configured image in managed mode".to_owned(),
            });
        }
        validate_ports(&ports)?;
        let ttl = self.service_ttl(ttl_s)?;
        let service = Service::new(run.request_id.clone(), ports, self.clock.as_ref(), ttl)?;
        let handle = self.start_work(run, Some((service, digest)))?;
        service_status(&handle)
    }

    fn service_ttl(&self, seconds: Option<u64>) -> Result<Duration, RunError> {
        let seconds = seconds.unwrap_or(DEFAULT_SERVICE_TTL_S.min(self.max_service_ttl_s));
        if !(1..=self.max_service_ttl_s).contains(&seconds) {
            return Err(RunError::BadRequest(format!(
                "service ttl_s must be 1..={} seconds",
                self.max_service_ttl_s
            )));
        }
        Ok(Duration::from_secs(seconds))
    }

    pub(crate) fn list_services(&self) -> Result<ServiceList, RunError> {
        if !self.enabled {
            return Err(RunError::Disabled);
        }
        let mut services: Vec<_> = self
            .registry
            .live_services()
            .iter()
            .filter_map(|handle| service_status(handle).ok())
            .collect();
        services.retain(|status| status.phase != ServicePhase::Finished);
        services.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        Ok(ServiceList {
            schema: SERVICE_LIST_SCHEMA.to_owned(),
            max_services: self.max_services,
            services,
        })
    }

    fn service_handle(&self, id: &str) -> Result<Arc<RunHandle>, RunError> {
        self.require_enabled()?;
        validate_request_id(id)?;
        self.registry
            .get(id, self.now_unix_ms())
            .filter(|handle| handle.service().is_some())
            .ok_or_else(|| unknown_service(id))
    }

    pub(crate) fn service_status(&self, id: &str) -> Result<ServiceStatus, RunError> {
        let handle = self.service_handle(id)?;
        service_status(&handle)
    }

    pub(crate) fn renew_service(
        &self,
        id: &str,
        ttl_s: Option<u64>,
    ) -> Result<ServiceStatus, RunError> {
        let handle = self.service_handle(id)?;
        let service = handle.service().ok_or_else(|| unknown_service(id))?;
        service.renew(self.clock.as_ref(), self.service_ttl(ttl_s)?)?;
        service_status(&handle)
    }

    pub(crate) fn stop_service(&self, id: &str) -> Result<ServiceStatus, RunError> {
        let handle = self.service_handle(id)?;
        handle.cancel();
        service_status(&handle)
    }

    pub(crate) fn service_log_tail(&self, id: &str) -> Result<ServiceLog, RunError> {
        let chunk = self.read_service_log(id, None)?;
        Ok(ServiceLog {
            schema: SERVICE_LOG_SCHEMA.to_owned(),
            content_base64: base64::encode(&chunk.bytes),
        })
    }

    /// Read up to one tail-sized chunk after a logical cursor. If it has fallen
    /// behind retention, resume at the oldest bytes still available.
    pub(crate) fn read_service_log(
        &self,
        id: &str,
        cursor: Option<u64>,
    ) -> Result<LogChunk, RunError> {
        match self.service_handle(id) {
            Ok(handle) => {
                let service = handle.service().ok_or_else(|| unknown_service(id))?;
                let writer = lock(&service.log);
                if let Some(writer) = writer.as_ref() {
                    let mut chunk = writer
                        .read_service_chunk(cursor)
                        .map_err(|error| RunError::Internal(error.to_string()))?;
                    chunk.finished = false;
                    return Ok(chunk);
                }
                if !handle.is_finished() && service.status(None).phase != ServicePhase::Finished {
                    return Ok(LogChunk {
                        next: cursor.unwrap_or(0),
                        bytes: Vec::new(),
                        finished: false,
                    });
                }
            }
            Err(RunError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        self.retained_logs(id)?
            .read_service_chunk(id, self.now_unix_ms(), cursor)
            .map_err(|error| RunError::Internal(error.to_string()))?
            .ok_or_else(|| RunError::NotFound(format!("no log retained for service {id:?}")))
    }
}

fn service_status(handle: &RunHandle) -> Result<ServiceStatus, RunError> {
    let service = handle
        .service()
        .ok_or_else(|| RunError::Internal("registered service has no lease".to_owned()))?;
    Ok(service.status(handle.result().map(|result| result.outcome)))
}

fn unknown_service(id: &str) -> RunError {
    RunError::NotFound(format!("unknown service {id:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct FakeClock {
        base: Instant,
        elapsed_ms: AtomicU64,
    }

    impl Clock for FakeClock {
        fn now_unix_ms(&self) -> u64 {
            100_000 + self.elapsed_ms.load(Ordering::SeqCst)
        }

        fn now_monotonic(&self) -> Instant {
            self.base + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    #[test]
    fn renew_resets_monotonic_deadline_and_refuses_expired_service() {
        let clock = FakeClock {
            base: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
        };
        let ttl = Duration::from_secs(1);
        let service = Service::new("svc".to_owned(), Vec::new(), &clock, ttl).unwrap();
        let handle = RunHandle::new("digest".to_owned(), Some(service));
        let service = handle.service().unwrap();
        clock.elapsed_ms.store(900, Ordering::SeqCst);
        service.renew(&clock, ttl).unwrap();
        assert_eq!(service.status(None).lease_until_unix_ms, 101_900);
        clock.elapsed_ms.store(1_899, Ordering::SeqCst);
        assert_eq!(service.status(None).phase, ServicePhase::Starting);
        clock.elapsed_ms.store(1_900, Ordering::SeqCst);
        assert!(matches!(
            service.renew(&clock, ttl),
            Err(RunError::Conflict {
                code: "service_ended",
                ..
            })
        ));
        service.watch_lease(&handle, &clock);
        assert!(handle.cancel_flag().load(Ordering::SeqCst));
        assert_eq!(service.status(None).phase, ServicePhase::Stopping);
        assert!(service.status(None).lease_expired);
    }

    #[test]
    fn port_table_must_match_declared_tcp_ports_on_ipv4_loopback() {
        let table = "9000/tcp -> 127.0.0.1:49152\n4173/tcp -> 127.0.0.1:49153\n";
        let addresses = published_addresses(table, &[4173, 9000]).unwrap().unwrap();
        assert_eq!(addresses[0].port(), 49153);
        assert_eq!(addresses[1].port(), 49152);
        assert!(published_addresses(table, &[9000, 4173, 80])
            .unwrap()
            .is_none());
        assert!(published_addresses(table, &[9000]).is_err());
        assert!(published_addresses("4173/tcp -> 0.0.0.0:49152\n", &[4173]).is_err());
        assert!(published_addresses("4173/udp -> 127.0.0.1:49152\n", &[4173]).is_err());
    }
}
