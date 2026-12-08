//! Lease and port lifecycle for a service using the ordinary run executor.

use std::collections::BTreeSet;
use std::net::SocketAddrV4;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{RunMode, RunOutcome, RunPhase, RunStage};
use barge::{Area, Barge, ErrorKind as BargeErrorKind, Root};
use barge_machine::{
    base64, validate_service_name, RunStreamEventKind, ServiceBinding, ServiceList, ServiceLog,
    ServicePhase, ServicePort, ServiceStart, ServiceStatus, SERVICE_LIST_SCHEMA,
    SERVICE_LOG_SCHEMA, SERVICE_STATUS_SCHEMA,
};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use super::logs::LogChunk;
use super::registry::RunHandle;
use super::{
    declare_area, ensure_adopted_root, lock, validate_request_id, RunError, RunManager, BUILDS_AREA,
};
use crate::config::DEFAULT_SERVICE_TTL_S;
use crate::Clock;

mod command;
mod ownership;

pub(super) use command::ServiceCommand;

const LEASE_POLL: Duration = Duration::from_millis(100);
const MAX_PORTS: usize = 32;

const SERVICE_BUILDS_AREA: &str = "service-builds";

pub(super) struct Service {
    id: String,
    name: Option<String>,
    // Immutable declarations used to configure the command before it launches.
    ports: Vec<ServicePort>,
    lease: Mutex<Lease>,
    changed: Condvar,
    tunnel_slots: Arc<Semaphore>,
    max_tunnels: usize,
}

struct Lease {
    deadline: Instant,
    until_unix_ms: u64,
    ttl: Duration,
    phase: ServicePhase,
    addresses: Vec<SocketAddrV4>,
    expired: bool,
    process_group: Option<u32>,
    broken: Option<String>,
    // Dropping the sender wakes all tunnels, including those still connecting.
    tunnel_lifetime: Option<watch::Sender<()>>,
}

pub(crate) struct ServiceTunnel {
    pub(crate) address: SocketAddrV4,
    pub(crate) group: Option<u32>,
    pub(crate) handle: Arc<RunHandle>,
    pub(crate) stopped: watch::Receiver<()>,
    pub(crate) _slot: OwnedSemaphorePermit,
}

impl ServiceTunnel {
    #[cfg(test)]
    pub(crate) fn test_live(address: SocketAddrV4) -> (Self, Arc<RunHandle>) {
        let service = Service::new(
            "permit-test".to_owned(),
            None,
            vec![ServicePort {
                name: "http".to_owned(),
                port: 1,
            }],
            &crate::SystemClock,
            Duration::from_secs(60),
            1,
        )
        .unwrap();
        let handle = Arc::new(RunHandle::new(String::new(), Some((0, service))));
        let service = handle.service().unwrap();
        service.set_process_group(1);
        service.publish_ready(&handle, &crate::SystemClock, vec![address]);
        let tunnel = service
            .tunnel(Arc::clone(&handle), "http", &crate::SystemClock)
            .unwrap();
        (tunnel, handle)
    }

    #[cfg(test)]
    pub(crate) fn test_is_running(handle: &RunHandle) -> bool {
        handle.service().unwrap().status(None, Instant::now()).phase == ServicePhase::Running
    }

    pub(crate) fn broken(&self, reason: String) {
        if let Some(service) = self.handle.service() {
            service.break_service(reason);
        }
    }
}

pub(crate) struct ServiceInspector(ownership::Inspector);

impl ServiceInspector {
    pub(crate) fn new(group: u32) -> Self {
        Self(ownership::Inspector::new(group))
    }

    pub(crate) fn inspect(
        &mut self,
        server: SocketAddrV4,
        client: SocketAddrV4,
    ) -> std::io::Result<(bool, bool, bool)> {
        let sockets = [
            ownership::Socket::Connection { server, client },
            ownership::Socket::Listener(server),
        ];
        let (found, fresh) = self.0.inspect(&sockets)?;
        match found.as_slice() {
            [connection, listener] => Ok((*connection, *listener, fresh)),
            _ => Err(std::io::Error::other("invalid socket inspection")),
        }
    }
    pub(crate) fn confirm(
        &mut self,
        server: SocketAddrV4,
        client: SocketAddrV4,
    ) -> std::io::Result<(bool, bool)> {
        let sockets = [
            ownership::Socket::Connection { server, client },
            ownership::Socket::Listener(server),
        ];
        let found = self.0.confirm(&sockets)?;
        match found.as_slice() {
            [connection, listener] => Ok((*connection, *listener)),
            _ => Err(std::io::Error::other("invalid socket inspection")),
        }
    }
}

impl Service {
    pub(super) fn new(
        id: String,
        name: Option<String>,
        ports: Vec<ServicePort>,
        now: &dyn Clock,
        ttl: Duration,
        max_tunnels: u16,
    ) -> Result<Self, RunError> {
        Ok(Self {
            id,
            name,
            ports,
            lease: Mutex::new(Lease {
                deadline: lease_deadline(now.now_monotonic(), ttl)?,
                until_unix_ms: lease_timestamp(now, ttl),
                ttl,
                phase: ServicePhase::Starting,
                addresses: Vec::new(),
                expired: false,
                process_group: None,
                broken: None,
                tunnel_lifetime: Some(watch::Sender::new(())),
            }),
            changed: Condvar::new(),
            tunnel_slots: Arc::new(Semaphore::new(usize::from(max_tunnels))),
            max_tunnels: usize::from(max_tunnels),
        })
    }

    pub(super) fn status(&self, outcome: Option<RunOutcome>, now: Instant) -> ServiceStatus {
        let lease = lock(&self.lease);
        let remaining_ms = lease.deadline.saturating_duration_since(now).as_millis();
        ServiceStatus {
            schema: SERVICE_STATUS_SCHEMA.to_owned(),
            id: self.id.clone(),
            name: self.name.clone(),
            phase: if outcome.is_some() {
                ServicePhase::Finished
            } else {
                lease.phase
            },
            lease_until_unix_ms: lease.until_unix_ms,
            lease_ttl_s: Some(lease.ttl.as_secs()),
            lease_remaining_ms: Some(u64::try_from(remaining_ms).unwrap_or(u64::MAX)),
            ports: self
                .ports
                .iter()
                .enumerate()
                .map(|(index, declared)| ServiceBinding {
                    declared: declared.clone(),
                    address: lease.addresses.get(index).copied(),
                })
                .collect(),
            active_tunnels: Some(self.max_tunnels - self.tunnel_slots.available_permits()),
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
        lease.ttl = ttl;
        self.changed.notify_all();
        Ok(())
    }

    pub(super) fn stopping(&self) {
        let mut lease = lock(&self.lease);
        if matches!(lease.phase, ServicePhase::Starting | ServicePhase::Running) {
            lease.phase = ServicePhase::Stopping;
        }
        lease.tunnel_lifetime.take();
        self.changed.notify_all();
    }

    fn set_process_group(&self, group: u32) {
        lock(&self.lease).process_group = Some(group);
    }

    fn broken_reason(&self) -> Option<String> {
        lock(&self.lease).broken.clone()
    }

    fn break_service(&self, reason: String) {
        let mut lease = lock(&self.lease);
        if lease.phase == ServicePhase::Running && lease.broken.is_none() {
            lease.broken = Some(reason);
            lease.phase = ServicePhase::Stopping;
            lease.addresses.clear();
            lease.tunnel_lifetime.take();
            self.changed.notify_all();
        }
    }

    fn close_tunnels(&self) {
        lock(&self.lease).tunnel_lifetime.take();
    }

    pub(super) fn finished(&self) {
        let mut lease = lock(&self.lease);
        lease.phase = ServicePhase::Finished;
        lease.tunnel_lifetime.take();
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
                lease.tunnel_lifetime.take();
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

    fn tunnel(
        &self,
        handle: Arc<RunHandle>,
        port: &str,
        clock: &dyn Clock,
    ) -> Result<ServiceTunnel, RunError> {
        let lease = lock(&self.lease);
        let stopped = lease
            .tunnel_lifetime
            .as_ref()
            .filter(|_| {
                lease.phase == ServicePhase::Running && clock.now_monotonic() < lease.deadline
            })
            .ok_or_else(|| RunError::Conflict {
                code: "service_not_live",
                message: format!("service {:?} is not running", self.id),
            })?
            .subscribe();
        let index = self
            .ports
            .iter()
            .position(|declared| declared.name == port)
            .ok_or_else(|| {
                RunError::NotFound(format!("service {:?} has no port {port:?}", self.id))
            })?;
        let address = lease
            .addresses
            .get(index)
            .copied()
            .filter(|addr| addr.ip().is_loopback() && addr.port() != 0)
            .ok_or_else(|| RunError::Internal("service port has no loopback address".to_owned()))?;
        let slot = Arc::clone(&self.tunnel_slots)
            .try_acquire_owned()
            .map_err(|_| RunError::Conflict {
                code: "service_tunnel_limit",
                message: format!("service {:?} tunnel limit is {}", self.id, self.max_tunnels),
            })?;
        Ok(ServiceTunnel {
            address,
            group: lease.process_group,
            handle,
            stopped,
            _slot: slot,
        })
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
        if !names.insert(name.to_ascii_uppercase()) {
            return Err(RunError::BadRequest(format!(
                "duplicate service port name {name:?}"
            )));
        }
        if *port == 0 {
            return Err(RunError::BadRequest(format!(
                "service port {name:?} must be nonzero"
            )));
        }
        if !numbers.insert(*port) {
            return Err(RunError::BadRequest(format!(
                "duplicate service port number {port}"
            )));
        }
    }
    Ok(())
}

impl RunHandle {
    pub(super) fn with_lease_watch(&self, clock: &dyn Clock, run: impl FnOnce()) {
        thread::scope(|scope| {
            if let Some(service) = self.service() {
                scope.spawn(|| service.watch_lease(self, clock));
            }
            run();
        });
    }

    pub(super) fn execution_limit(&self, budget_ms: u64) -> Duration {
        self.service()
            .map_or(Duration::from_millis(budget_ms), |_| Duration::MAX)
    }

    pub(super) fn service_sync_cancelled(&self) -> bool {
        self.service().is_some() && self.cancel_flag().load(Ordering::SeqCst)
    }

    pub(super) fn build_workspace(
        &self,
        barge: &Barge,
        volume: &str,
        repo_hash: &str,
        batch_slot: u32,
    ) -> Result<(Area, Root), RunError> {
        if let Some(slot) = self.service_slot() {
            let area = declare_area(barge, volume, SERVICE_BUILDS_AREA)?;
            let root = service_workspace(&area, slot)?;
            return Ok((area, root));
        }
        let area = declare_area(barge, volume, BUILDS_AREA)?;
        let root = ensure_adopted_root(&area, &format!("slot-{repo_hash}-{batch_slot}"), "slot")?;
        Ok((area, root))
    }

    pub(super) fn phase_service(&self, phase: RunPhase) -> Option<(&Service, &Self)> {
        self.service()
            .filter(|_| phase == RunPhase::Command)
            .map(|service| (service, self))
    }
}

fn service_workspace(area: &Area, slot: u32) -> Result<Root, RunError> {
    let label = format!("service-slot-{slot}");
    let roots = area
        .list_without_bytes()
        .map_err(|error| RunError::Internal(format!("cannot list service workspaces: {error}")))?;
    for old in roots.roots.iter().filter(|root| root.label == label) {
        match area.evict(&old.id) {
            Ok(eviction) if !eviction.deleted => {
                return Err(RunError::Internal(format!(
                    "cannot delete service workspace {}: {:?}",
                    old.id, eviction.kept_reason
                )));
            }
            Ok(_) => {}
            // Volume pruning may have evicted the root after the listing.
            Err(error) if error.kind() == BargeErrorKind::NotFound => {}
            Err(error) => {
                return Err(RunError::Internal(format!(
                    "cannot evict service workspace {}: {error}",
                    old.id
                )))
            }
        }
    }
    area.create_root(&label)
        .map_err(|error| RunError::Internal(format!("cannot create service workspace: {error}")))
}

impl RunManager {
    pub(crate) fn start_service(
        self: &Arc<Self>,
        request: ServiceStart,
    ) -> Result<ServiceStatus, RunError> {
        self.require_enabled()?;
        let digest = request.request_digest();
        let ServiceStart {
            run,
            ttl_s,
            ports,
            name,
            ..
        } = request;
        let name = name
            .as_deref()
            .map(validate_service_name)
            .transpose()
            .map_err(|error| RunError::BadRequest(error.message().to_owned()))?;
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
        if run.command_offline {
            return Err(RunError::BadRequest(
                "services require networking".to_owned(),
            ));
        }
        if !run.outputs.is_empty() || run.outputs_max_bytes.is_some() {
            return Err(RunError::BadRequest(
                "services do not collect declared outputs".to_owned(),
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
        let service = Service::new(
            run.request_id.clone(),
            name,
            ports,
            self.clock.as_ref(),
            ttl,
            self.max_service_tunnels,
        )?;
        let handle = self.start_work(run, Some((service, digest)))?;
        self.status_of(&handle)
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
            .filter_map(|handle| self.status_of(handle).ok())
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
        self.status_of(&handle)
    }

    fn status_of(&self, handle: &RunHandle) -> Result<ServiceStatus, RunError> {
        let service = handle
            .service()
            .ok_or_else(|| RunError::Internal("registered service has no lease".to_owned()))?;
        Ok(service.status(
            handle.result().map(|result| result.outcome),
            self.clock.now_monotonic(),
        ))
    }

    pub(crate) fn service_tunnel(&self, id: &str, port: &str) -> Result<ServiceTunnel, RunError> {
        let handle = self.service_handle(id)?;
        let service = handle.service().ok_or_else(|| unknown_service(id))?;
        service.tunnel(Arc::clone(&handle), port, self.clock.as_ref())
    }

    pub(crate) fn renew_service(
        &self,
        id: &str,
        ttl_s: Option<u64>,
    ) -> Result<ServiceStatus, RunError> {
        let handle = self.service_handle(id)?;
        let service = handle.service().ok_or_else(|| unknown_service(id))?;
        service.renew(self.clock.as_ref(), self.service_ttl(ttl_s)?)?;
        self.status_of(&handle)
    }

    pub(crate) fn stop_service(&self, id: &str) -> Result<ServiceStatus, RunError> {
        let handle = self.service_handle(id)?;
        handle.cancel();
        self.status_of(&handle)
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
                let writer = lock(handle.log());
                if let Some(writer) = writer.as_ref() {
                    let mut chunk = writer
                        .read_service_chunk(cursor)
                        .map_err(|error| RunError::Internal(error.to_string()))?;
                    chunk.finished = false;
                    return Ok(chunk);
                }
                if !handle.is_finished() && lock(&service.lease).phase != ServicePhase::Finished {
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

fn unknown_service(id: &str) -> RunError {
    RunError::NotFound(format!("unknown service {id:?}"))
}

#[cfg(test)]
mod tests {
    use super::command::published_addresses;
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicU64;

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
    fn reused_service_slot_has_one_workspace_and_a_fresh_path() {
        use barge::testing::TempDir;
        use barge::{FakeOs, ManualClock, VolumeRegistration};

        let temp = TempDir::new("service-workspaces").unwrap();
        let mount = temp.child("volume");
        std::fs::create_dir(&mount).unwrap();
        let os = FakeOs::with_volume(&mount, "11111111-2222-3333-4444-555555555555", 10 << 30);
        let barge = Barge::open_with(
            temp.child("state"),
            Arc::new(os),
            Arc::new(ManualClock::new(0)),
        )
        .unwrap();
        barge
            .register_volume(VolumeRegistration::new("Builds", mount))
            .unwrap();
        let area = declare_area(&barge, "Builds", SERVICE_BUILDS_AREA).unwrap();
        let slot0 = service_workspace(&area, 0).unwrap();
        let slot1 = service_workspace(&area, 1).unwrap();
        std::fs::write(slot0.path.join("prepare-output"), b"old").unwrap();

        let next = service_workspace(&area, 0).unwrap();
        assert_ne!(next.path, slot0.path);
        assert!(!slot0.path.exists());
        assert!(!next.path.join("prepare-output").exists());
        assert!(slot1.path.exists());
        assert_eq!(area.list_without_bytes().unwrap().roots.len(), 2);
    }

    #[test]
    fn refuses_invalid_port_declarations() {
        let port = |name: &str, port| ServicePort {
            name: name.to_owned(),
            port,
        };
        for (ports, reason) in [
            (
                vec![port("http", 4173), port("HTTP", 9000)],
                "duplicate service port name",
            ),
            (
                vec![port("http", 4173), port("other", 4173)],
                "duplicate service port number",
            ),
            (vec![port("not-valid", 4173)], "invalid service port name"),
            (vec![port("1http", 4173)], "invalid service port name"),
            (vec![port("", 4173)], "invalid service port name"),
            (vec![port("http", 0)], "must be nonzero"),
            (
                (1..=33)
                    .map(|number| port(&format!("port{number}"), number))
                    .collect(),
                "at most 32 ports",
            ),
        ] {
            assert_bad_request(validate_ports(&ports), reason);
        }
    }

    fn assert_bad_request<T: std::fmt::Debug>(result: Result<T, RunError>, reason: &str) {
        let error = result.unwrap_err();
        assert!(
            matches!(&error, RunError::BadRequest(message) if message.contains(reason)),
            "{error:?}"
        );
    }

    #[test]
    fn refuses_out_of_range_leases_and_unsupported_start_requests() {
        use barge::run::{OutputSpec, RunOwner, RunVersion};
        use barge_machine::RunStartRequest;

        let config = crate::config::RunsConfig {
            enabled: true,
            volume: Some("Builds".to_owned()),
            mode: Some(RunMode::Workstation),
            max_service_ttl_s: 900,
            ..Default::default()
        };
        let manager = |config| {
            Arc::new(RunManager::new(
                config,
                "test".to_owned(),
                Arc::new(crate::SystemClock),
            ))
        };
        let runs = manager(&config);
        let mut request = RunStartRequest::new(
            "fixture",
            "repo",
            "deadbeef",
            "tree",
            vec!["fixture".to_owned()],
            BTreeMap::new(),
            0,
            0,
            RunOwner::Checkout("/unused".into()),
        );
        let start = |request| ServiceStart::new(request, None, Vec::new());
        assert_bad_request(
            runs.start_service(start(request.clone())),
            "require a version 2 run request",
        );
        request.version = RunVersion::V2;
        let disabled = manager(&crate::config::RunsConfig {
            max_services: 0,
            ..config.clone()
        });
        assert_eq!(
            disabled.start_service(start(request.clone())).unwrap_err(),
            RunError::Conflict {
                code: "services_disabled",
                message: "runs.max_services is zero".to_owned()
            },
        );

        for ttl in [0, 901] {
            assert_bad_request(
                runs.start_service(ServiceStart::new(request.clone(), Some(ttl), Vec::new())),
                "ttl_s must be 1..=900 seconds",
            );
        }
        assert_eq!(runs.service_ttl(None).unwrap(), Duration::from_secs(900));

        request.command_offline = true;
        assert_bad_request(
            runs.start_service(start(request.clone())),
            "require networking",
        );
        request.command_offline = false;
        request.outputs.push(OutputSpec {
            path: "out".to_owned(),
            max_bytes: 1,
        });
        assert_bad_request(
            runs.start_service(start(request.clone())),
            "do not collect declared outputs",
        );
        request.outputs.clear();
        request.outputs_max_bytes = Some(1);
        assert_bad_request(
            runs.start_service(start(request)),
            "do not collect declared outputs",
        );
    }

    #[test]
    fn renew_resets_monotonic_deadline_and_refuses_expired_service() {
        let clock = FakeClock {
            base: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
        };
        let ttl = Duration::from_secs(1);
        let service = Service::new("svc".to_owned(), None, Vec::new(), &clock, ttl, 0).unwrap();
        let handle = RunHandle::new("digest".to_owned(), Some((0, service)));
        let service = handle.service().unwrap();
        clock.elapsed_ms.store(900, Ordering::SeqCst);
        service.renew(&clock, ttl).unwrap();
        assert_eq!(
            service
                .status(None, clock.now_monotonic())
                .lease_until_unix_ms,
            101_900
        );
        clock.elapsed_ms.store(1_899, Ordering::SeqCst);
        assert_eq!(
            service.status(None, clock.now_monotonic()).phase,
            ServicePhase::Starting
        );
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
        let status = service.status(None, clock.now_monotonic());
        assert_eq!(status.phase, ServicePhase::Stopping);
        assert!(status.lease_expired);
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

    #[test]
    fn service_name_is_validated_stored_and_optional_for_older_clients() {
        use barge::run::{RunOwner, RunVersion};
        use barge_machine::RunStartRequest;

        let config = crate::config::RunsConfig {
            enabled: true,
            volume: Some("Builds".to_owned()),
            mode: Some(RunMode::Workstation),
            max_service_ttl_s: 900,
            ..Default::default()
        };
        let runs = Arc::new(RunManager::new(
            &config,
            "test".to_owned(),
            Arc::new(crate::SystemClock),
        ));
        let mut request = RunStartRequest::new(
            "fixture",
            "repo",
            "deadbeef",
            "tree",
            vec!["fixture".to_owned()],
            BTreeMap::new(),
            0,
            0,
            RunOwner::Checkout("/unused".into()),
        );
        request.version = RunVersion::V2;

        // Invalid DNS label name is refused before starting.
        let invalid = ServiceStart::new(request.clone(), None, Vec::new()).with_name("bad.name");
        assert_bad_request(runs.start_service(invalid), "invalid service name");

        // Valid name is normalized and exposed on status; omitted name remains None.
        let clock = FakeClock {
            base: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
        };
        let named = Service::new(
            "svc-named".to_owned(),
            Some("proof".to_owned()),
            Vec::new(),
            &clock,
            Duration::from_secs(60),
            1,
        )
        .unwrap();
        assert_eq!(
            named.status(None, clock.now_monotonic()).name.as_deref(),
            Some("proof")
        );

        let legacy = Service::new(
            "svc-legacy".to_owned(),
            None,
            Vec::new(),
            &clock,
            Duration::from_secs(60),
            1,
        )
        .unwrap();
        assert_eq!(legacy.status(None, clock.now_monotonic()).name, None);
    }
}
