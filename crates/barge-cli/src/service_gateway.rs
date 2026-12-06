//! Gateway route registration, half-TTL lease renewal, and cleanup for service forwards.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use barge_gateway::{Client, Error as GatewayError, Owner, Paths, Route, RouteEntry};
use barge_machine::{auth, sanitize_service_name, ForwardedPort};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::time::{interval_at, timeout, Instant, MissedTickBehavior};

/// Default gateway route lease duration for forwarded service ports.
pub(crate) const GATEWAY_ROUTE_LEASE: Duration = Duration::from_secs(60);
const SAME_OWNER_PROBE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Debug)]
struct RegisteredRoute {
    name: String,
    upstream: String,
    expires_at: Instant,
    in_flight: bool,
    // Kept open until after `unregister_all` completes so concurrent forwards
    // of the same service cannot overwrite or delete this claim.
    _lock: File,
}

#[derive(Debug)]
struct CleanupRoute {
    name: String,
    expires_at: Instant,
    _lock: File,
}

/// Active gateway registrations owned by a running service forward.
#[derive(Debug)]
pub(crate) struct GatewaySession {
    client: Client,
    owner: Owner,
    routes: Vec<RegisteredRoute>,
    cleanup_only: Vec<CleanupRoute>,
    lease: Duration,
}

impl GatewaySession {
    /// Connect to a running gateway host and register one TLS route per
    /// forwarded port. If no host answers, returns the ports unchanged and
    /// `None`. Colliding or refused routes warn on stderr while keeping
    /// localhost forwarding.
    pub(crate) async fn register_for_forward(
        control_socket: Option<&Path>,
        mut ports: Vec<ForwardedPort>,
        service_id: &str,
        service_name: &str,
        machine_name: &str,
        total_service_ports: usize,
        lease: Duration,
    ) -> (Vec<ForwardedPort>, Option<Self>) {
        let socket = match control_socket {
            Some(path) => path.to_path_buf(),
            None => match production_control_socket() {
                Some(path) => path,
                None => return (ports, None),
            },
        };
        let mut client = match Client::connect(&socket).await {
            Ok(client) => client,
            Err(error) if is_no_host(&error) => return (ports, None),
            Err(error) => {
                eprintln!("barge: gateway unavailable: {error}");
                return (ports, None);
            }
        };
        let status = match client.status().await {
            Ok(status) => status,
            Err(error) if is_no_host(&error) => return (ports, None),
            Err(error) => {
                eprintln!("barge: gateway unavailable: {error}");
                return (ports, None);
            }
        };
        let https_port = status.endpoints.https.port();
        let tld = status
            .local_tlds
            .first()
            .map(String::as_str)
            .unwrap_or("test");

        let route_names: Vec<String> = ports
            .iter()
            .map(|port| {
                build_route_name(
                    service_name,
                    machine_name,
                    &port.port,
                    total_service_ports,
                    tld,
                )
            })
            .collect();
        let collided = colliding_route_names(&ports, &route_names);

        let existing = match client.list().await {
            Ok(entries) => entries,
            Err(error) if is_no_host(&error) => return (ports, None),
            Err(error) => {
                eprintln!("barge: gateway unavailable: {error}");
                return (ports, None);
            }
        };

        let owner = Owner::new("barge", service_id);
        let mut registered = Vec::new();
        let mut cleanup_only = Vec::new();
        for (port, route_name) in ports.iter_mut().zip(route_names) {
            if collided.contains_key(&route_name) {
                continue;
            }
            let lock = match acquire_route_lock(&socket, &route_name) {
                Ok(Some(lock)) => lock,
                Ok(None) => {
                    eprintln!(
                        "barge: route {route_name} is already held by another active forward"
                    );
                    continue;
                }
                Err(error) => {
                    eprintln!("barge: cannot lock gateway route {route_name}: {error}");
                    continue;
                }
            };
            let upstream = port.local_address.to_string();
            if same_owner_target_is_live(&existing, &route_name, &owner, &upstream).await {
                eprintln!("barge: route {route_name} is already held by another active forward");
                continue;
            }
            let mut route = Route::new(&route_name, &upstream, owner.clone());
            route.tls = true;
            route.lease = Some(lease);
            match client.register(route).await {
                Ok(_) => {
                    port.url = Some(https_url(&route_name, https_port));
                    registered.push(RegisteredRoute {
                        name: route_name,
                        upstream,
                        expires_at: Instant::now() + lease,
                        in_flight: false,
                        _lock: lock,
                    });
                }
                Err(error) if is_ambiguous_register_error(&error) => {
                    match reconcile_route(&mut client, &route_name, &owner, &upstream).await {
                        Reconciled::Committed => {
                            port.url = Some(https_url(&route_name, https_port));
                            registered.push(RegisteredRoute {
                                name: route_name,
                                upstream,
                                expires_at: Instant::now() + lease,
                                in_flight: false,
                                _lock: lock,
                            });
                        }
                        Reconciled::NotCommitted => {
                            eprintln!("barge: {error}");
                        }
                        Reconciled::Unknown => {
                            eprintln!("barge: {error}");
                            if !try_unregister(&mut client, &route_name, &owner, false).await {
                                cleanup_only.push(CleanupRoute {
                                    name: route_name,
                                    expires_at: Instant::now() + lease,
                                    _lock: lock,
                                });
                            }
                        }
                    }
                }
                Err(error) => {
                    eprintln!("barge: {error}");
                }
            }
        }
        if registered.is_empty() && cleanup_only.is_empty() {
            return (ports, None);
        }
        (
            ports,
            Some(Self {
                client,
                owner,
                routes: registered,
                cleanup_only,
                lease,
            }),
        )
    }

    /// Renew every registered route at half its lease TTL and retry any
    /// unresolved cleanup claims until the host confirms removal. Never
    /// returns so it can run alongside `ServiceForward::run` inside `tokio::select!`.
    pub(crate) async fn renew_loop(&mut self) {
        let half = (self.lease / 2).max(Duration::from_millis(1));
        let cleanup_interval = half.min(Duration::from_secs(1));
        let mut renew_ticker = interval_at(Instant::now() + half, half);
        renew_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut cleanup_ticker = interval_at(Instant::now() + cleanup_interval, cleanup_interval);
        cleanup_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            match (self.routes.is_empty(), self.cleanup_only.is_empty()) {
                (true, true) => std::future::pending::<()>().await,
                (false, true) => {
                    renew_ticker.tick().await;
                    self.renew_once().await;
                }
                (true, false) => {
                    cleanup_ticker.tick().await;
                    self.cleanup_once().await;
                }
                (false, false) => {
                    tokio::select! {
                        _ = renew_ticker.tick() => self.renew_once().await,
                        _ = cleanup_ticker.tick() => self.cleanup_once().await,
                    }
                }
            }
        }
    }

    async fn renew_once(&mut self) {
        let mut index = 0;
        while index < self.routes.len() {
            let name = self.routes[index].name.clone();
            let upstream = self.routes[index].upstream.clone();
            let prev_expires = self.routes[index].expires_at;
            // Extend conservatively before awaiting so cancellation of `renew_loop`
            // after the host commits cannot leave `unregister_all` with a stale deadline.
            self.routes[index].in_flight = true;
            self.routes[index].expires_at = Instant::now() + self.lease;
            match self.client.renew(&name, &self.owner, self.lease).await {
                Ok(_) => {
                    self.routes[index].in_flight = false;
                    self.routes[index].expires_at = Instant::now() + self.lease;
                    index += 1;
                }
                Err(GatewayError::Conflict { .. }) => {
                    self.routes.remove(index);
                    eprintln!("barge: gateway route {name} lost to another owner");
                }
                Err(GatewayError::NotFound(_)) => {
                    self.routes[index].expires_at = Instant::now() + self.lease;
                    let mut fresh = Route::new(&name, &upstream, self.owner.clone());
                    fresh.tls = true;
                    fresh.lease = Some(self.lease);
                    match self.client.register(fresh).await {
                        Ok(_) => {
                            self.routes[index].in_flight = false;
                            self.routes[index].expires_at = Instant::now() + self.lease;
                            index += 1;
                        }
                        Err(GatewayError::Conflict { .. }) => {
                            self.routes.remove(index);
                            eprintln!("barge: gateway route {name} lost to another owner");
                        }
                        Err(error) => {
                            self.routes[index].in_flight = false;
                            if is_ambiguous_register_error(&error) && !is_no_host(&error) {
                                self.routes[index].expires_at = Instant::now() + self.lease;
                            } else {
                                self.routes[index].expires_at = prev_expires;
                            }
                            eprintln!("barge: gateway re-registration for {name} failed: {error}");
                            index += 1;
                        }
                    }
                }
                Err(error) => {
                    self.routes[index].in_flight = false;
                    if is_ambiguous_register_error(&error) && !is_no_host(&error) {
                        self.routes[index].expires_at = Instant::now() + self.lease;
                    } else {
                        self.routes[index].expires_at = prev_expires;
                    }
                    eprintln!("barge: gateway renewal for {name} failed: {error}");
                    index += 1;
                }
            }
        }
    }

    async fn cleanup_once(&mut self) {
        retry_cleanup_claims(&mut self.client, &self.owner, &mut self.cleanup_only, false).await;
        let now = Instant::now();
        self.cleanup_only.retain(|claim| now < claim.expires_at);
    }

    /// Remove every active and uncertain claim before exiting, retrying under
    /// lock while a host is unavailable until removal is confirmed or the
    /// claim's lease expires so a restarted host cannot restore it.
    pub(crate) async fn unregister_all(mut self) {
        let cancel_deadline = Instant::now() + self.lease;
        let mut pending: Vec<CleanupRoute> = self
            .routes
            .drain(..)
            .map(|route| CleanupRoute {
                name: route.name,
                expires_at: if route.in_flight {
                    route.expires_at.max(cancel_deadline)
                } else {
                    route.expires_at
                },
                _lock: route._lock,
            })
            .chain(self.cleanup_only.drain(..))
            .collect();

        retry_cleanup_claims(&mut self.client, &self.owner, &mut pending, false).await;
        let now = Instant::now();
        pending.retain(|claim| now < claim.expires_at);
        if pending.is_empty() {
            return;
        }

        eprintln!(
            "barge: gateway unavailable on stop; keeping {} route lock(s) until removal or lease expiry",
            pending.len()
        );
        let retry_step =
            ((self.lease / 2).max(Duration::from_millis(1))).min(Duration::from_secs(1));
        let mut ticker = interval_at(Instant::now() + retry_step, retry_step);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        while !pending.is_empty() {
            let now = Instant::now();
            pending.retain(|claim| now < claim.expires_at);
            let Some(next_expiry) = pending.iter().map(|claim| claim.expires_at).min() else {
                break;
            };
            tokio::select! {
                _ = ticker.tick() => {
                    retry_cleanup_claims(&mut self.client, &self.owner, &mut pending, false).await;
                }
                () = tokio::time::sleep_until(next_expiry) => {
                    retry_cleanup_claims(&mut self.client, &self.owner, &mut pending, false).await;
                }
            }
        }
    }
}

enum Reconciled {
    Committed,
    NotCommitted,
    Unknown,
}

fn is_ambiguous_register_error(error: &GatewayError) -> bool {
    matches!(
        error,
        GatewayError::Io(_) | GatewayError::Protocol(_) | GatewayError::Remote(_)
    )
}

async fn reconcile_route(
    client: &mut Client,
    route_name: &str,
    owner: &Owner,
    upstream: &str,
) -> Reconciled {
    match client.list().await {
        Ok(entries) => {
            if entries.iter().any(|entry| {
                entry.route.name == route_name
                    && entry.route.owner == *owner
                    && entry.route.upstream.as_deref() == Some(upstream)
            }) {
                Reconciled::Committed
            } else {
                Reconciled::NotCommitted
            }
        }
        Err(_) => Reconciled::Unknown,
    }
}

async fn retry_cleanup_claims(
    client: &mut Client,
    owner: &Owner,
    claims: &mut Vec<CleanupRoute>,
    warn_no_host: bool,
) {
    let mut index = 0;
    while index < claims.len() {
        let name = claims[index].name.clone();
        if try_unregister(client, &name, owner, warn_no_host).await {
            claims.remove(index);
        } else {
            index += 1;
        }
    }
}

async fn try_unregister(
    client: &mut Client,
    name: &str,
    owner: &Owner,
    warn_no_host: bool,
) -> bool {
    match client.unregister(name, owner).await {
        Ok(_) | Err(GatewayError::NotFound(_) | GatewayError::Conflict { .. }) => true,
        Err(error) if is_no_host(&error) => {
            if warn_no_host {
                eprintln!("barge: could not remove gateway route {name}: {error}");
            }
            false
        }
        Err(error) => {
            eprintln!("barge: could not remove gateway route {name}: {error}");
            false
        }
    }
}

fn colliding_route_names(
    ports: &[ForwardedPort],
    route_names: &[String],
) -> HashMap<String, Vec<String>> {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for (port, route_name) in ports.iter().zip(route_names) {
        groups
            .entry(route_name.clone())
            .or_default()
            .push(port.port.clone());
    }
    groups.retain(|route_name, names| {
        if names.len() > 1 {
            eprintln!(
                "barge: gateway route name collision for ports {} -> {route_name}; keeping them on localhost",
                names.join(", ")
            );
            true
        } else {
            false
        }
    });
    groups
}

fn acquire_route_lock(control_socket: &Path, route_name: &str) -> io::Result<Option<File>> {
    let runtime_dir = control_socket.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "gateway control socket has no parent directory",
        )
    })?;
    let lock_dir = runtime_dir.join("barge-forward-locks");
    match DirBuilder::new().mode(0o700).create(&lock_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let dir_meta = fs::symlink_metadata(&lock_dir)?;
    let uid = current_uid();
    if !dir_meta.is_dir() || dir_meta.uid() != uid || dir_meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be an owner-only directory", lock_dir.display()),
        ));
    }

    let digest = auth::hex(&Sha256::digest(route_name.as_bytes()));
    let lock_path = lock_dir.join(format!("{digest}.lock"));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be an owner-only regular file", lock_path.display()),
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn current_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    unsafe { libc::geteuid() }
}

async fn same_owner_target_is_live(
    existing: &[RouteEntry],
    route_name: &str,
    owner: &Owner,
    our_upstream: &str,
) -> bool {
    let Some(entry) = existing
        .iter()
        .find(|entry| entry.route.name == route_name && entry.route.owner == *owner)
    else {
        return false;
    };
    let Some(upstream) = entry.route.upstream.as_deref() else {
        return false;
    };
    if upstream == our_upstream {
        return false;
    }
    matches!(
        timeout(SAME_OWNER_PROBE_TIMEOUT, TcpStream::connect(upstream)).await,
        Ok(Ok(_))
    )
}

pub(crate) fn build_route_name(
    service_name: &str,
    machine_name: &str,
    port_name: &str,
    total_service_ports: usize,
    tld: &str,
) -> String {
    let service = sanitize_service_name(service_name);
    let machine = sanitize_service_name(machine_name);
    let suffix = tld.trim_matches('.');
    let suffix = if suffix.is_empty() { "test" } else { suffix };
    if total_service_ports <= 1 || port_name.eq_ignore_ascii_case("http") {
        format!("{service}.{machine}.{suffix}")
    } else {
        let port = sanitize_service_name(port_name);
        format!("{port}.{service}.{machine}.{suffix}")
    }
}

fn https_url(route_name: &str, https_port: u16) -> String {
    if https_port == 443 {
        format!("https://{route_name}")
    } else {
        format!("https://{route_name}:{https_port}")
    }
}

fn production_control_socket() -> Option<PathBuf> {
    Paths::production().ok().map(|paths| paths.control)
}

fn is_no_host(error: &GatewayError) -> bool {
    matches!(
        error,
        GatewayError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::Permissions;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use barge_gateway::{
        elect, Certificate, CertificateIssuer, Clock, Config, Election, Endpoints, Host,
    };
    use barge_machine::{
        DaemonClient, MachineLink, Path as MachinePath, ServiceBinding, ServicePhase, ServicePort,
        ServiceStatus, SERVICE_STATUS_SCHEMA, SERVICE_TUNNEL_PROTOCOL,
    };
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener as AsyncTcpListener, TcpStream as AsyncTcpStream};
    use tokio::sync::{oneshot, Notify};
    use tokio::task::JoinHandle;

    use crate::service::run_forward_async;

    #[derive(Clone)]
    struct FakeClock(Arc<Mutex<SystemTime>>);

    impl FakeClock {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(SystemTime::now())))
        }

        fn millis(&self) -> u64 {
            u64::try_from(
                self.0
                    .lock()
                    .unwrap()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap()
        }

        fn advance(&self, duration: Duration) {
            *self.0.lock().unwrap() += duration;
        }
    }

    impl std::fmt::Debug for FakeClock {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeClock").finish_non_exhaustive()
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> SystemTime {
            *self.0.lock().unwrap()
        }
    }

    struct TestCa {
        issuer: CertifiedIssuer<'static, KeyPair>,
    }

    impl TestCa {
        fn new() -> Self {
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            Self {
                issuer: CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap(),
            }
        }
    }

    impl std::fmt::Debug for TestCa {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TestCa").finish_non_exhaustive()
        }
    }

    impl CertificateIssuer for TestCa {
        fn issue(&self, name: &str) -> io::Result<Certificate> {
            let key = KeyPair::generate().map_err(io::Error::other)?;
            let cert = CertificateParams::new(vec![name.to_owned()])
                .map_err(io::Error::other)?
                .signed_by(&key, &self.issuer)
                .map_err(io::Error::other)?;
            Ok(Certificate::from_pem(
                cert.pem().into_bytes(),
                key.serialize_pem().into_bytes(),
            ))
        }
    }

    struct PrivateGateway {
        _dir: Option<tempfile::TempDir>,
        root: PathBuf,
        stop: Option<oneshot::Sender<()>>,
        task: Option<JoinHandle<()>>,
        endpoints: Endpoints,
    }

    impl PrivateGateway {
        async fn start(tlds: Vec<&str>, clock: Option<FakeClock>) -> Self {
            let dir = tempfile::Builder::new()
                .prefix("barge-svc-gw-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
                .unwrap();
            let mut host = Self::start_in(dir.path(), tlds, clock).await;
            host._dir = Some(dir);
            host
        }

        async fn start_in(root: &Path, tlds: Vec<&str>, clock: Option<FakeClock>) -> Self {
            let mut config = Config::private(root).with_issuer(TestCa::new());
            config.local_tlds = tlds.into_iter().map(ToOwned::to_owned).collect();
            if let Some(clock) = clock {
                config = config.with_clock(clock);
            }
            let Election::Host(host) = elect(config).await.unwrap() else {
                panic!("private fixture already had a host");
            };
            let endpoints = host.endpoints().clone();
            let (stop, shutdown) = oneshot::channel();
            let task = tokio::spawn(Host::serve(*host, async move {
                let _ = shutdown.await;
            }));
            Self {
                _dir: None,
                root: root.to_path_buf(),
                stop: Some(stop),
                task: Some(task),
                endpoints,
            }
        }

        fn root(&self) -> &Path {
            &self.root
        }

        async fn client(&self) -> Client {
            Client::connect(&self.endpoints.control).await.unwrap()
        }

        async fn stop(mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
        }
    }

    impl Drop for PrivateGateway {
        fn drop(&mut self) {
            if let Some(task) = &self.task {
                task.abort();
            }
        }
    }

    struct StubServiceDaemon {
        addr: SocketAddr,
        finished: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
    }

    impl StubServiceDaemon {
        fn start(service_id: &str, service_name: Option<&str>, ports: &[&str]) -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let finished = Arc::new(AtomicBool::new(false));
            let shutdown = Arc::new(AtomicBool::new(false));
            let id = service_id.to_owned();
            let name = service_name.map(ToOwned::to_owned);
            let port_names: Vec<String> = ports.iter().map(|p| (*p).to_owned()).collect();
            let finished_flag = Arc::clone(&finished);
            let shutdown_flag = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                while !shutdown_flag.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let id = id.clone();
                            let name = name.clone();
                            let port_names = port_names.clone();
                            let finished_flag = Arc::clone(&finished_flag);
                            std::thread::spawn(move || {
                                handle_stub_connection(
                                    &mut stream,
                                    &id,
                                    name.as_deref(),
                                    &port_names,
                                    &finished_flag,
                                );
                            });
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                finished,
                shutdown,
            }
        }

        fn link(&self) -> MachineLink {
            MachineLink::new(
                vec![(
                    MachinePath::Lan,
                    DaemonClient::at(format!("http://{}", self.addr)),
                )],
                None,
            )
        }

        fn status(&self, id: &str, name: Option<&str>, ports: &[&str]) -> ServiceStatus {
            ServiceStatus {
                schema: SERVICE_STATUS_SCHEMA.to_owned(),
                id: id.to_owned(),
                name: name.map(ToOwned::to_owned),
                phase: ServicePhase::Running,
                lease_until_unix_ms: 60_000,
                lease_ttl_s: Some(60),
                lease_remaining_ms: Some(60_000),
                ports: ports
                    .iter()
                    .enumerate()
                    .map(|(index, port)| ServiceBinding {
                        declared: ServicePort {
                            name: (*port).to_owned(),
                            port: 4000 + u16::try_from(index).unwrap(),
                        },
                        address: Some(SocketAddrV4::new(
                            Ipv4Addr::LOCALHOST,
                            30_000 + u16::try_from(index).unwrap(),
                        )),
                    })
                    .collect(),
                active_tunnels: Some(0),
                lease_expired: false,
                outcome: None,
            }
        }

        fn mark_finished(&self) {
            self.finished.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for StubServiceDaemon {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
        }
    }

    fn handle_stub_connection(
        stream: &mut std::net::TcpStream,
        id: &str,
        name: Option<&str>,
        port_names: &[String],
        finished: &AtomicBool,
    ) {
        let mut buf = Vec::new();
        let mut byte = [0_u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if stream.read_exact(&mut byte).is_err() {
                return;
            }
            buf.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&buf);
        let target = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1));
        if target.is_some_and(|path| path.ends_with("/connect")) {
            let upgrade = format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {SERVICE_TUNNEL_PROTOCOL}\r\n\r\n"
            );
            if stream.write_all(upgrade.as_bytes()).is_err() {
                return;
            }
            let _ = stream.write_all(b"tunnel-ok");
            let _ = stream.shutdown(std::net::Shutdown::Write);
            return;
        }
        let phase = if finished.load(Ordering::SeqCst) {
            "finished"
        } else {
            "running"
        };
        let ports: Vec<_> = port_names
            .iter()
            .enumerate()
            .map(|(index, port)| {
                serde_json::json!({
                    "name": port,
                    "port": 4000 + index,
                    "address": format!("127.0.0.1:{}", 30000 + index),
                })
            })
            .collect();
        let mut body = serde_json::json!({
            "schema": SERVICE_STATUS_SCHEMA,
            "id": id,
            "phase": phase,
            "lease_until_unix_ms": 60000,
            "active_tunnels": 0,
            "ports": ports,
        });
        if let Some(name) = name {
            body["name"] = serde_json::json!(name);
        }
        let body = body.to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
    }

    #[test]
    fn naming_rules_match_single_http_and_multi_port_specs() {
        assert_eq!(
            build_route_name("proof", "bazzite", "web", 1, "test"),
            "proof.bazzite.test"
        );
        assert_eq!(
            build_route_name("proof", "bazzite", "http", 2, "test"),
            "proof.bazzite.test"
        );
        assert_eq!(
            build_route_name("proof", "bazzite", "admin", 2, "test"),
            "admin.proof.bazzite.test"
        );
        assert_eq!(
            build_route_name("proof", "bazzite", "api", 2, "test"),
            "api.proof.bazzite.test"
        );
        assert_eq!(
            build_route_name("My_App", "dev_box", "my_api", 2, "dev.example.com"),
            "my-api.my-app.dev-box.dev.example.com"
        );
        assert_eq!(
            https_url("proof.bazzite.test", 443),
            "https://proof.bazzite.test"
        );
        assert_eq!(
            https_url("proof.bazzite.test", 18443),
            "https://proof.bazzite.test:18443"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn registers_on_bind_renews_with_fake_clock_and_removes_on_exit() {
        let clock = FakeClock::new();
        let start_ms = clock.millis();
        let gateway = PrivateGateway::start(vec!["custom.test", "test"], Some(clock.clone())).await;
        let https_port = gateway.endpoints.https.port();
        let daemon = StubServiceDaemon::start("svc-1", Some("app"), &["http", "admin"]);
        let status = daemon.status("svc-1", Some("app"), &["http", "admin"]);
        let bindings = vec![
            ("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            (
                "admin".to_owned(),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            ),
        ];

        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let control = gateway.endpoints.control.clone();
        let link = daemon.link();
        let runner = tokio::spawn(async move {
            run_forward_async(
                link,
                "bazzite",
                status,
                None,
                bindings,
                false,
                false,
                Some(&control),
                Duration::from_secs(20),
                |_id, ports| {
                    let _ = ready_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });

        let published = ready_rx.await.unwrap();
        assert_eq!(published.len(), 2);
        assert_eq!(
            published[0].url.as_deref(),
            Some(format!("https://app.bazzite.custom.test:{https_port}").as_str())
        );
        assert_eq!(
            published[1].url.as_deref(),
            Some(format!("https://admin.app.bazzite.custom.test:{https_port}").as_str())
        );

        let mut client = gateway.client().await;
        let routes = client.list().await.unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].route.name, "admin.app.bazzite.custom.test");
        assert_eq!(routes[0].route.owner, Owner::new("barge", "svc-1"));
        assert!(routes[0].route.tls);
        assert_eq!(routes[0].expires_at_ms, Some(start_ms + 20_000));
        assert_eq!(routes[1].route.name, "app.bazzite.custom.test");
        assert_eq!(routes[1].expires_at_ms, Some(start_ms + 20_000));

        // Advance past half the 20s lease using the fake clock and paused tokio time.
        clock.advance(Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(10)).await;
        loop {
            let routes = client.list().await.unwrap();
            if routes
                .iter()
                .all(|entry| entry.expires_at_ms == Some(start_ms + 30_000))
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Advance another half-TTL to confirm repeated renewal prevents expiry.
        clock.advance(Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(10)).await;
        loop {
            let routes = client.list().await.unwrap();
            if routes
                .iter()
                .all(|entry| entry.expires_at_ms == Some(start_ms + 40_000))
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Simulate Ctrl-C exit and confirm routes are removed.
        stop.notify_one();
        let err = runner.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("interrupted"));
        assert!(client.list().await.unwrap().is_empty());
        gateway.stop().await;
    }

    #[tokio::test]
    async fn removes_routes_when_remote_service_stops() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let daemon = StubServiceDaemon::start("svc-stop", Some("web"), &["web"]);
        let status = daemon.status("svc-stop", Some("web"), &["web"]);
        let bindings = vec![("web".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];

        let (ready_tx, ready_rx) = oneshot::channel();
        let control = gateway.endpoints.control.clone();
        let link = daemon.link();
        let runner = tokio::spawn(async move {
            run_forward_async(
                link,
                "bazzite",
                status,
                None,
                bindings,
                false,
                false,
                Some(&control),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_tx.send(ports.to_vec());
                    Ok(())
                },
                std::future::pending(),
            )
            .await
        });

        let published = ready_rx.await.unwrap();
        assert!(published[0].url.is_some());
        let mut client = gateway.client().await;
        assert_eq!(client.list().await.unwrap().len(), 1);
        assert_eq!(
            client.list().await.unwrap()[0].route.name,
            "web.bazzite.test"
        );

        daemon.mark_finished();
        let err = runner.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("svc-stop"));
        assert!(client.list().await.unwrap().is_empty());
        gateway.stop().await;
    }

    #[tokio::test]
    async fn takeover_refusal_keeps_forwarding_on_localhost() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let mut client = gateway.client().await;
        let competing_listener = AsyncTcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let competing_owner = Owner::new("effigy", "other-checkout");
        client
            .register(Route::new(
                "app.bazzite.test",
                competing_listener.local_addr().unwrap().to_string(),
                competing_owner.clone(),
            ))
            .await
            .unwrap();

        let daemon = StubServiceDaemon::start("svc-conflict", Some("app"), &["http", "admin"]);
        let status = daemon.status("svc-conflict", Some("app"), &["http", "admin"]);
        let bindings = vec![
            ("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            (
                "admin".to_owned(),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            ),
        ];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let control = gateway.endpoints.control.clone();
        let link = daemon.link();
        let runner = tokio::spawn(async move {
            run_forward_async(
                link,
                "bazzite",
                status,
                None,
                bindings,
                false,
                false,
                Some(&control),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });

        let published = ready_rx.await.unwrap();
        // Conflicted `http` has no gateway URL, while unconflicted `admin` succeeds.
        assert_eq!(published[0].port, "http");
        assert_eq!(published[0].url, None);
        assert_eq!(published[1].port, "admin");
        assert!(published[1].url.is_some());

        // Forwarding on localhost still works for the conflicted port.
        let mut stream = AsyncTcpStream::connect(published[0].local_address)
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"tunnel-ok");

        // On exit, our `admin` route is removed and the competing owner keeps `app.bazzite.test`.
        stop.notify_one();
        let _ = runner.await.unwrap();
        let remaining = client.list().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].route.name, "app.bazzite.test");
        assert_eq!(remaining[0].route.owner, competing_owner);
        gateway.stop().await;
    }

    #[tokio::test]
    async fn no_host_and_no_names_keep_localhost_urls() {
        let missing_dir = tempfile::Builder::new()
            .prefix("barge-no-gw-")
            .tempdir_in("/tmp")
            .unwrap();
        let missing_socket = missing_dir.path().join("control.sock");
        let daemon = StubServiceDaemon::start("svc-local", Some("app"), &["http"]);
        let status = daemon.status("svc-local", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];

        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn(async move {
            run_forward_async(
                link,
                "bazzite",
                status,
                None,
                bindings,
                false,
                false,
                Some(&missing_socket),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });

        let published = ready_rx.await.unwrap();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].url, None);
        assert!(!missing_dir.path().join("control.sock").exists());
        stop.notify_one();
        let _ = runner.await.unwrap();

        // Also confirm `--no-names` skips registration even when a gateway is running.
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let status = daemon.status("svc-local", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let control = gateway.endpoints.control.clone();
        let link = daemon.link();
        let runner = tokio::spawn(async move {
            run_forward_async(
                link,
                "bazzite",
                status,
                None,
                bindings,
                false,
                true,
                Some(&control),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });
        let published = ready_rx.await.unwrap();
        assert_eq!(published[0].url, None);
        assert!(gateway.client().await.list().await.unwrap().is_empty());
        stop.notify_one();
        let _ = runner.await.unwrap();
        gateway.stop().await;
    }

    #[derive(Default)]
    struct ProxyControl {
        hold_renew: AtomicBool,
        hold_renew_reply_after_commit: AtomicBool,
        drop_register_reply: AtomicBool,
        stop_listener_on_register: AtomicBool,
        fail_register_after_commit: AtomicBool,
        fail_list_and_first_unregister: AtomicBool,
        renew_in_flight: Notify,
        renew_committed: Notify,
        failed_register: Notify,
        stop_accept: Notify,
        listener_stopped: Notify,
        unregister_count: std::sync::atomic::AtomicUsize,
    }

    async fn start_control_proxy(
        target: PathBuf,
        proxy_path: PathBuf,
        ctrl: Arc<ProxyControl>,
    ) -> JoinHandle<()> {
        let listener = tokio::net::UnixListener::bind(&proxy_path).unwrap();
        fs::set_permissions(&proxy_path, Permissions::from_mode(0o600)).unwrap();
        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    accepted = listener.accept() => accepted.ok().map(|(stream, _)| stream),
                    () = ctrl.stop_accept.notified() => None,
                };
                let Some(mut client) = accept else {
                    drop(listener);
                    ctrl.listener_stopped.notify_waiters();
                    break;
                };
                let target = target.clone();
                let ctrl = Arc::clone(&ctrl);
                tokio::spawn(async move {
                    let Ok(mut upstream) = tokio::net::UnixStream::connect(&target).await else {
                        return;
                    };
                    // Forward the Hello handshake in both directions.
                    let Some(hello) = read_frame(&mut client).await else {
                        return;
                    };
                    if write_frame(&mut upstream, &hello).await.is_err() {
                        return;
                    }
                    let Some(server_hello) = read_frame(&mut upstream).await else {
                        return;
                    };
                    if write_frame(&mut client, &server_hello).await.is_err() {
                        return;
                    }
                    while let Some(frame) = read_frame(&mut client).await {
                        let text = String::from_utf8_lossy(&frame);
                        let is_renew = text.contains("\"op\":\"renew\"");
                        let is_register = text.contains("\"op\":\"register\"");
                        let is_unregister = text.contains("\"op\":\"unregister\"");
                        let is_list = text.contains("\"op\":\"list\"");
                        if is_renew && ctrl.hold_renew.load(Ordering::SeqCst) {
                            ctrl.renew_in_flight.notify_one();
                            std::future::pending::<()>().await;
                        }
                        if is_list
                            && !ctrl.drop_register_reply.load(Ordering::SeqCst)
                            && ctrl.fail_list_and_first_unregister.load(Ordering::SeqCst)
                        {
                            let failed = serde_json::json!({
                                "Err": {
                                    "kind": "failed",
                                    "message": "simulated reconcile list failure"
                                }
                            });
                            let _ = write_frame(&mut client, &serde_json::to_vec(&failed).unwrap())
                                .await;
                            continue;
                        }
                        if is_unregister
                            && !ctrl.drop_register_reply.load(Ordering::SeqCst)
                            && ctrl
                                .fail_list_and_first_unregister
                                .swap(false, Ordering::SeqCst)
                        {
                            let failed = serde_json::json!({
                                "Err": {
                                    "kind": "failed",
                                    "message": "simulated initial cleanup failure"
                                }
                            });
                            let _ = write_frame(&mut client, &serde_json::to_vec(&failed).unwrap())
                                .await;
                            continue;
                        }
                        if write_frame(&mut upstream, &frame).await.is_err() {
                            break;
                        }
                        let Some(reply) = read_frame(&mut upstream).await else {
                            break;
                        };
                        if is_renew
                            && ctrl
                                .hold_renew_reply_after_commit
                                .swap(false, Ordering::SeqCst)
                        {
                            // Renewal committed on upstream; hold reply so cancelling the
                            // forward drops the in-flight `renew` future before it resolves.
                            ctrl.renew_committed.notify_one();
                            std::future::pending::<()>().await;
                        }
                        if is_register && ctrl.drop_register_reply.swap(false, Ordering::SeqCst) {
                            // Registration committed on upstream; drop reply and close socket.
                            break;
                        }
                        if is_register
                            && ctrl.stop_listener_on_register.swap(false, Ordering::SeqCst)
                        {
                            // Registration committed on upstream; drop the proxy listener
                            // so reconciliation and unregister observe ConnectionRefused.
                            ctrl.stop_accept.notify_one();
                            ctrl.listener_stopped.notified().await;
                            break;
                        }
                        if is_register
                            && ctrl
                                .fail_register_after_commit
                                .swap(false, Ordering::SeqCst)
                        {
                            let failed = serde_json::json!({
                                "Err": {
                                    "kind": "failed",
                                    "message": "simulated post-commit dir sync error"
                                }
                            });
                            let _ = write_frame(&mut client, &serde_json::to_vec(&failed).unwrap())
                                .await;
                            continue;
                        }
                        if is_unregister {
                            ctrl.unregister_count.fetch_add(1, Ordering::SeqCst);
                        }
                        if is_register
                            && String::from_utf8_lossy(&reply).contains("\"kind\":\"failed\"")
                        {
                            ctrl.failed_register.notify_one();
                        }
                        if write_frame(&mut client, &reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        })
    }

    async fn read_frame(stream: &mut tokio::net::UnixStream) -> Option<Vec<u8>> {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).await.ok()?;
        let size = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; size];
        stream.read_exact(&mut body).await.ok()?;
        Some(body)
    }

    async fn write_frame(stream: &mut tokio::net::UnixStream, body: &[u8]) -> io::Result<()> {
        let len = u32::try_from(body.len()).unwrap().to_be_bytes();
        stream.write_all(&len).await?;
        stream.write_all(body).await
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_during_in_flight_renewal_still_unregisters_routes() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-proxy-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl {
            hold_renew: AtomicBool::new(true),
            ..Default::default()
        });
        let proxy = start_control_proxy(
            gateway.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start("svc-inflight", Some("app"), &["http"]);
        let status = daemon.status("svc-inflight", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(20),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        assert!(published[0].url.is_some());
        let mut client = gateway.client().await;
        assert_eq!(client.list().await.unwrap().len(), 1);

        // Advance to half TTL and wait until `renew` is suspended mid-await.
        tokio::time::advance(Duration::from_secs(10)).await;
        ctrl.renew_in_flight.notified().await;

        // Cancel the forward while renewal is in flight; cleanup must still unregister.
        stop.notify_one();
        let err = runner.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("interrupted"));
        assert_eq!(ctrl.unregister_count.load(Ordering::SeqCst), 1);
        assert!(client.list().await.unwrap().is_empty());

        proxy.abort();
        gateway.stop().await;
    }

    #[tokio::test]
    async fn concurrent_forwards_of_same_service_protect_active_claim_in_both_exit_orders() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let mut client = gateway.client().await;
        let daemon = StubServiceDaemon::start("svc-concurrent", Some("app"), &["http"]);

        // Exit order 1: second forward exits first while first keeps the route.
        let status_a = daemon.status("svc-concurrent", Some("app"), &["http"]);
        let (ready_a_tx, ready_a_rx) = oneshot::channel();
        let stop_a = Arc::new(Notify::new());
        let stop_a_wait = Arc::clone(&stop_a);
        let control_a = gateway.endpoints.control.clone();
        let link_a = daemon.link();
        let runner_a = tokio::spawn(async move {
            run_forward_async(
                link_a,
                "bazzite",
                status_a,
                None,
                vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))],
                false,
                false,
                Some(&control_a),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_a_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_a_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });
        let ports_a = ready_a_rx.await.unwrap();
        assert!(ports_a[0].url.is_some());

        let status_b = daemon.status("svc-concurrent", Some("app"), &["http"]);
        let (ready_b_tx, ready_b_rx) = oneshot::channel();
        let stop_b = Arc::new(Notify::new());
        let stop_b_wait = Arc::clone(&stop_b);
        let control_b = gateway.endpoints.control.clone();
        let link_b = daemon.link();
        let runner_b = tokio::spawn(async move {
            run_forward_async(
                link_b,
                "bazzite",
                status_b,
                None,
                vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))],
                false,
                false,
                Some(&control_b),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_b_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_b_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });
        let ports_b = ready_b_rx.await.unwrap();
        assert_eq!(ports_b[0].url, None);

        let routes = client.list().await.unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0].route.upstream.as_deref(),
            Some(ports_a[0].local_address.to_string().as_str())
        );

        stop_b.notify_one();
        let _ = runner_b.await.unwrap();
        let routes = client.list().await.unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(
            routes[0].route.upstream.as_deref(),
            Some(ports_a[0].local_address.to_string().as_str())
        );

        stop_a.notify_one();
        let _ = runner_a.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());

        // Exit order 2: first forward exits first while second keeps forwarding on localhost.
        let status_a = daemon.status("svc-concurrent", Some("app"), &["http"]);
        let (ready_a_tx, ready_a_rx) = oneshot::channel();
        let stop_a = Arc::new(Notify::new());
        let stop_a_wait = Arc::clone(&stop_a);
        let control_a = gateway.endpoints.control.clone();
        let link_a = daemon.link();
        let runner_a = tokio::spawn(async move {
            run_forward_async(
                link_a,
                "bazzite",
                status_a,
                None,
                vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))],
                false,
                false,
                Some(&control_a),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_a_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_a_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });
        let ports_a = ready_a_rx.await.unwrap();
        assert!(ports_a[0].url.is_some());

        let status_b = daemon.status("svc-concurrent", Some("app"), &["http"]);
        let (ready_b_tx, ready_b_rx) = oneshot::channel();
        let stop_b = Arc::new(Notify::new());
        let stop_b_wait = Arc::clone(&stop_b);
        let control_b = gateway.endpoints.control.clone();
        let link_b = daemon.link();
        let runner_b = tokio::spawn(async move {
            run_forward_async(
                link_b,
                "bazzite",
                status_b,
                None,
                vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))],
                false,
                false,
                Some(&control_b),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_b_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_b_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });
        let ports_b = ready_b_rx.await.unwrap();
        assert_eq!(ports_b[0].url, None);

        stop_a.notify_one();
        let _ = runner_a.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());

        let mut stream = AsyncTcpStream::connect(ports_b[0].local_address)
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"tunnel-ok");

        stop_b.notify_one();
        let _ = runner_b.await.unwrap();
        gateway.stop().await;
    }

    #[tokio::test]
    async fn colliding_sanitized_port_names_are_refused_before_publishing() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let mut client = gateway.client().await;
        let daemon =
            StubServiceDaemon::start("svc-collide", Some("app"), &["http", "api_v1", "api__v1"]);
        let status = daemon.status("svc-collide", Some("app"), &["http", "api_v1", "api__v1"]);
        let bindings = vec![
            ("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)),
            (
                "api_v1".to_owned(),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            ),
            (
                "api__v1".to_owned(),
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            ),
        ];

        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let control = gateway.endpoints.control.clone();
        let link = daemon.link();
        let runner = tokio::spawn(async move {
            run_forward_async(
                link,
                "bazzite",
                status,
                None,
                bindings,
                false,
                false,
                Some(&control),
                Duration::from_secs(60),
                |_id, ports| {
                    let _ = ready_tx.send(ports.to_vec());
                    Ok(())
                },
                async move {
                    stop_wait.notified().await;
                    crate::Error::refused("service forward interrupted")
                },
            )
            .await
        });

        let published = ready_rx.await.unwrap();
        assert_eq!(published.len(), 3);
        assert!(published[0].url.is_some());
        assert_eq!(published[1].url, None);
        assert_eq!(published[2].url, None);

        let routes = client.list().await.unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].route.name, "app.bazzite.test");

        for port in &published[1..] {
            let mut stream = AsyncTcpStream::connect(port.local_address).await.unwrap();
            stream.shutdown().await.unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"tunnel-ok");
        }

        stop.notify_one();
        let _ = runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());
        gateway.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn failed_reregistration_after_not_found_retains_route_and_recovers() {
        let clock = FakeClock::new();
        let gateway = PrivateGateway::start(vec!["test"], Some(clock.clone())).await;
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-retry-proxy-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl::default());
        let proxy = start_control_proxy(
            gateway.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start("svc-retry", Some("app"), &["http"]);
        let status = daemon.status("svc-retry", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(20),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        assert!(published[0].url.is_some());
        let mut client = gateway.client().await;
        assert_eq!(client.list().await.unwrap().len(), 1);

        // Expire the route on the host's fake clock and flush the empty table to disk.
        clock.advance(Duration::from_secs(25));
        assert!(!client
            .unregister("nonexistent.test", &Owner::new("other", "flush"))
            .await
            .unwrap());
        assert!(client.list().await.unwrap().is_empty());

        // Block durable route saves so re-registration fails transiently after NotFound.
        let store = gateway.root().join("routes.json");
        let backup = gateway.root().join("routes.json.bak");
        fs::rename(&store, &backup).unwrap();
        fs::create_dir(&store).unwrap();

        tokio::time::advance(Duration::from_secs(10)).await;
        ctrl.failed_register.notified().await;
        assert!(client.list().await.unwrap().is_empty());

        // Restore the route store and confirm the retained entry re-registers on the next tick.
        fs::remove_dir(&store).unwrap();
        fs::rename(&backup, &store).unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        loop {
            let routes = client.list().await.unwrap();
            if routes.len() == 1 && routes[0].route.name == "app.bazzite.test" {
                break;
            }
            tokio::task::yield_now().await;
        }

        stop.notify_one();
        let _ = runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());

        proxy.abort();
        gateway.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn lost_register_reply_reconciles_committed_route_renews_and_cleans_up() {
        let clock = FakeClock::new();
        let start_ms = clock.millis();
        let gateway = PrivateGateway::start(vec!["test"], Some(clock.clone())).await;
        let https_port = gateway.endpoints.https.port();
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-lost-reply-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl {
            drop_register_reply: AtomicBool::new(true),
            ..Default::default()
        });
        let proxy = start_control_proxy(
            gateway.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start("svc-lost-reply", Some("app"), &["http"]);
        let status = daemon.status("svc-lost-reply", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(20),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        assert_eq!(
            published[0].url.as_deref(),
            Some(format!("https://app.bazzite.test:{https_port}").as_str())
        );
        // Lock must remain held after reconciling the lost reply.
        assert!(acquire_route_lock(&proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        let mut client = gateway.client().await;
        let routes = client.list().await.unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].expires_at_ms, Some(start_ms + 20_000));

        // Half-TTL renewal must still fire for the reconciled route.
        clock.advance(Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(10)).await;
        loop {
            let routes = client.list().await.unwrap();
            if routes[0].expires_at_ms == Some(start_ms + 30_000) {
                break;
            }
            tokio::task::yield_now().await;
        }

        stop.notify_one();
        let _ = runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());

        proxy.abort();
        gateway.stop().await;
    }

    #[tokio::test]
    async fn post_commit_register_error_reconciles_committed_route_and_cleans_up() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let https_port = gateway.endpoints.https.port();
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-post-commit-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl {
            fail_register_after_commit: AtomicBool::new(true),
            ..Default::default()
        });
        let proxy = start_control_proxy(
            gateway.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start("svc-post-commit", Some("app"), &["http"]);
        let status = daemon.status("svc-post-commit", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(60),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        assert_eq!(
            published[0].url.as_deref(),
            Some(format!("https://app.bazzite.test:{https_port}").as_str())
        );
        assert!(acquire_route_lock(&proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        let mut client = gateway.client().await;
        assert_eq!(client.list().await.unwrap().len(), 1);

        stop.notify_one();
        let _ = runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());

        proxy.abort();
        gateway.stop().await;
    }

    #[tokio::test]
    async fn unreconciled_ambiguous_register_retains_lock_and_cleans_up_on_exit() {
        let gateway = PrivateGateway::start(vec!["test"], None).await;
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-unreconciled-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl {
            drop_register_reply: AtomicBool::new(true),
            fail_list_and_first_unregister: AtomicBool::new(true),
            ..Default::default()
        });
        let proxy = start_control_proxy(
            gateway.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start("svc-unknown", Some("app"), &["http"]);
        let status = daemon.status("svc-unknown", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(60),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        // Reconciliation failed, so no HTTPS URL is advertised, but the lock and
        // exit cleanup keep ownership until the forward exits.
        assert_eq!(published[0].url, None);
        assert!(acquire_route_lock(&proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        let mut client = gateway.client().await;
        assert_eq!(client.list().await.unwrap().len(), 1);

        stop.notify_one();
        let _ = runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());

        proxy.abort();
        gateway.stop().await;
    }

    struct UnavailableRestartHarness {
        gateway_dir: tempfile::TempDir,
        _proxy_dir: tempfile::TempDir,
        clock: FakeClock,
        proxy_sock: PathBuf,
        proxy: JoinHandle<()>,
        _daemon: StubServiceDaemon,
        stop: Arc<Notify>,
        runner: JoinHandle<crate::Result<()>>,
    }

    async fn setup_committed_register_with_unavailable_host(
        service_id: &str,
    ) -> UnavailableRestartHarness {
        let gateway_dir = tempfile::Builder::new()
            .prefix("barge-gw-restart-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let clock = FakeClock::new();
        let gateway1 =
            PrivateGateway::start_in(gateway_dir.path(), vec!["test"], Some(clock.clone())).await;
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-unavail-proxy-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl {
            stop_listener_on_register: AtomicBool::new(true),
            ..Default::default()
        });
        let proxy1 = start_control_proxy(
            gateway1.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start(service_id, Some("app"), &["http"]);
        let status = daemon.status(service_id, Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(20),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        // Both reconcile and initial unregister saw ConnectionRefused, so no HTTPS URL
        // is advertised while the uncertain claim and per-route lock are retained.
        assert_eq!(published[0].url, None);
        assert!(acquire_route_lock(&proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        let _ = proxy1.await;
        gateway1.stop().await;

        UnavailableRestartHarness {
            gateway_dir,
            _proxy_dir: proxy_dir,
            clock,
            proxy_sock,
            proxy: tokio::spawn(async {}),
            _daemon: daemon,
            stop,
            runner,
        }
    }

    async fn restart_host_and_proxy(harness: &mut UnavailableRestartHarness) -> PrivateGateway {
        let gateway2 = PrivateGateway::start_in(
            harness.gateway_dir.path(),
            vec!["test"],
            Some(harness.clock.clone()),
        )
        .await;
        // Verify the restarted host reloaded the unexpired committed route from routes.json.
        assert_eq!(gateway2.client().await.list().await.unwrap().len(), 1);
        let _ = fs::remove_file(&harness.proxy_sock);
        harness.proxy = start_control_proxy(
            gateway2.endpoints.control.clone(),
            harness.proxy_sock.clone(),
            Arc::new(ProxyControl::default()),
        )
        .await;
        gateway2
    }

    #[tokio::test(start_paused = true)]
    async fn committed_register_with_unavailable_host_cleans_up_when_host_restarts() {
        let mut harness =
            setup_committed_register_with_unavailable_host("svc-restart-while-running").await;
        let gateway2 = restart_host_and_proxy(&mut harness).await;
        let mut client = gateway2.client().await;

        // Background cleanup retries once the host returns and removes the reloaded route
        // while the forward is still running, releasing the route lock once confirmed.
        tokio::time::advance(Duration::from_secs(1)).await;
        loop {
            if client.list().await.unwrap().is_empty()
                && acquire_route_lock(&harness.proxy_sock, "app.bazzite.test")
                    .unwrap()
                    .is_some()
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        harness.stop.notify_one();
        let _ = harness.runner.await.unwrap();
        harness.proxy.abort();
        gateway2.stop().await;
    }

    #[tokio::test]
    async fn committed_register_with_unavailable_host_cleans_up_on_exit_after_host_restart() {
        let mut harness =
            setup_committed_register_with_unavailable_host("svc-restart-before-exit").await;
        let gateway2 = restart_host_and_proxy(&mut harness).await;
        let mut client = gateway2.client().await;

        // Even if the forward exits immediately after the host restarts (before the
        // background retry fires), exit cleanup removes the reloaded route.
        harness.stop.notify_one();
        let _ = harness.runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());
        assert!(acquire_route_lock(&harness.proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_some());

        harness.proxy.abort();
        gateway2.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stop_while_host_unavailable_retains_lock_until_host_restarts_and_cleans_up() {
        let mut harness =
            setup_committed_register_with_unavailable_host("svc-stop-while-unavail").await;

        // Stop the forward while the host is still unavailable. Cleanup must keep the
        // uncertain claim and its route lock alive rather than exiting immediately.
        harness.stop.notify_one();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(!harness.runner.is_finished());
        assert!(acquire_route_lock(&harness.proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        // Only now restart the host; it reloads the unexpired route from routes.json,
        // and the still-waiting exit cleanup removes it and releases the lock.
        let gateway2 = restart_host_and_proxy(&mut harness).await;
        let mut client = gateway2.client().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = harness.runner.await.unwrap();
        assert!(client.list().await.unwrap().is_empty());
        assert!(acquire_route_lock(&harness.proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_some());

        harness.proxy.abort();
        gateway2.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stop_while_host_unavailable_releases_claim_once_lease_expires() {
        let harness =
            setup_committed_register_with_unavailable_host("svc-stop-lease-expires").await;

        harness.stop.notify_one();
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(!harness.runner.is_finished());
        assert!(acquire_route_lock(&harness.proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        // Once the lease has expired on both host and forward clocks, a restarted host
        // can no longer restore the claim, so exit cleanup finishes and frees the lock.
        harness.clock.advance(Duration::from_secs(25));
        tokio::time::advance(Duration::from_secs(11)).await;
        let _ = harness.runner.await.unwrap();
        assert!(acquire_route_lock(&harness.proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_some());

        let gateway2 = PrivateGateway::start_in(
            harness.gateway_dir.path(),
            vec!["test"],
            Some(harness.clock.clone()),
        )
        .await;
        assert!(gateway2.client().await.list().await.unwrap().is_empty());
        gateway2.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_committed_renewal_keeps_extended_deadline_when_host_unavailable() {
        let gateway_dir = tempfile::Builder::new()
            .prefix("barge-gw-renew-cancel-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let clock = FakeClock::new();
        let start_ms = clock.millis();
        let gateway1 =
            PrivateGateway::start_in(gateway_dir.path(), vec!["test"], Some(clock.clone())).await;
        let proxy_dir = tempfile::Builder::new()
            .prefix("barge-renew-cancel-proxy-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let proxy_sock = proxy_dir.path().join("control.sock");
        let ctrl = Arc::new(ProxyControl {
            hold_renew_reply_after_commit: AtomicBool::new(true),
            ..Default::default()
        });
        let proxy1 = start_control_proxy(
            gateway1.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::clone(&ctrl),
        )
        .await;

        let daemon = StubServiceDaemon::start("svc-renew-cancel", Some("app"), &["http"]);
        let status = daemon.status("svc-renew-cancel", Some("app"), &["http"]);
        let bindings = vec![("http".to_owned(), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))];
        let (ready_tx, ready_rx) = oneshot::channel();
        let stop = Arc::new(Notify::new());
        let stop_wait = Arc::clone(&stop);
        let link = daemon.link();
        let runner = tokio::spawn({
            let proxy_sock = proxy_sock.clone();
            async move {
                run_forward_async(
                    link,
                    "bazzite",
                    status,
                    None,
                    bindings,
                    false,
                    false,
                    Some(&proxy_sock),
                    Duration::from_secs(20),
                    |_id, ports| {
                        let _ = ready_tx.send(ports.to_vec());
                        Ok(())
                    },
                    async move {
                        stop_wait.notified().await;
                        crate::Error::refused("service forward interrupted")
                    },
                )
                .await
            }
        });

        let published = ready_rx.await.unwrap();
        assert!(published[0].url.is_some());
        assert_eq!(
            gateway1.client().await.list().await.unwrap()[0].expires_at_ms,
            Some(start_ms + 20_000)
        );

        // Trigger the half-TTL renewal, let the host commit `start_ms + 30_000`, and
        // hold the reply in flight before stopping the host and cancelling `renew_loop`.
        clock.advance(Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(10)).await;
        ctrl.renew_committed.notified().await;
        assert_eq!(
            gateway1.client().await.list().await.unwrap()[0].expires_at_ms,
            Some(start_ms + 30_000)
        );

        ctrl.stop_accept.notify_one();
        ctrl.listener_stopped.notified().await;
        proxy1.abort();
        gateway1.stop().await;
        stop.notify_one();

        // Advancing past the original 20s deadline (25s total) must keep the session
        // and lock alive because the cancelled renewal extended the claim to 30s.
        clock.advance(Duration::from_secs(15));
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert!(!runner.is_finished());
        assert!(acquire_route_lock(&proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_none());

        // Restarting the host before the renewed 30s deadline restores the route from
        // disk, and the still-waiting exit cleanup removes it and frees the lock.
        let gateway2 =
            PrivateGateway::start_in(gateway_dir.path(), vec!["test"], Some(clock.clone())).await;
        let mut client2 = gateway2.client().await;
        assert_eq!(client2.list().await.unwrap().len(), 1);
        let _ = fs::remove_file(&proxy_sock);
        let proxy2 = start_control_proxy(
            gateway2.endpoints.control.clone(),
            proxy_sock.clone(),
            Arc::new(ProxyControl::default()),
        )
        .await;

        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = runner.await.unwrap();
        assert!(client2.list().await.unwrap().is_empty());
        assert!(acquire_route_lock(&proxy_sock, "app.bazzite.test")
            .unwrap()
            .is_some());

        proxy2.abort();
        gateway2.stop().await;
    }
}
