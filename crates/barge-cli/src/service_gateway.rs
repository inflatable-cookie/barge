//! Gateway route registration, half-TTL lease renewal, and cleanup for service forwards.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use barge_gateway::{Client, Error as GatewayError, Owner, Paths, Route};
use barge_machine::{sanitize_service_name, ForwardedPort};
use tokio::time::{interval_at, Instant, MissedTickBehavior};

/// Default gateway route lease duration for forwarded service ports.
pub(crate) const GATEWAY_ROUTE_LEASE: Duration = Duration::from_secs(60);

#[derive(Debug)]
struct RegisteredRoute {
    name: String,
    upstream: String,
}

/// Active gateway registrations owned by a running service forward.
#[derive(Debug)]
pub(crate) struct GatewaySession {
    client: Client,
    owner: Owner,
    routes: Vec<RegisteredRoute>,
    lease: Duration,
}

impl GatewaySession {
    /// Connect to a running gateway host and register one TLS route per
    /// forwarded port. If no host answers, returns the ports unchanged and
    /// `None`. Refused routes warn on stderr while keeping localhost forwarding.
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
        let owner = Owner::new("barge", service_id);
        let mut registered = Vec::new();
        for port in &mut ports {
            let route_name = build_route_name(
                service_name,
                machine_name,
                &port.port,
                total_service_ports,
                tld,
            );
            let upstream = port.local_address.to_string();
            let mut route = Route::new(&route_name, &upstream, owner.clone());
            route.tls = true;
            route.lease = Some(lease);
            match client.register(route).await {
                Ok(_) => {
                    port.url = Some(https_url(&route_name, https_port));
                    registered.push(RegisteredRoute {
                        name: route_name,
                        upstream,
                    });
                }
                Err(error) => {
                    eprintln!("barge: {error}");
                }
            }
        }
        if registered.is_empty() {
            return (ports, None);
        }
        (
            ports,
            Some(Self {
                client,
                owner,
                routes: registered,
                lease,
            }),
        )
    }

    /// Renew every registered route at half its lease TTL. Never returns so it
    /// can run alongside `ServiceForward::run` inside `tokio::select!`.
    pub(crate) async fn renew_loop(&mut self) {
        let half = (self.lease / 2).max(Duration::from_millis(1));
        let mut ticker = interval_at(Instant::now() + half, half);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            if self.routes.is_empty() {
                std::future::pending::<()>().await;
            }
            ticker.tick().await;
            self.renew_once().await;
        }
    }

    async fn renew_once(&mut self) {
        let mut keep = Vec::with_capacity(self.routes.len());
        for route in std::mem::take(&mut self.routes) {
            match self
                .client
                .renew(&route.name, &self.owner, self.lease)
                .await
            {
                Ok(_) => keep.push(route),
                Err(GatewayError::Conflict { .. }) => {
                    eprintln!("barge: gateway route {} lost to another owner", route.name);
                }
                Err(GatewayError::NotFound(_)) => {
                    let mut fresh = Route::new(&route.name, &route.upstream, self.owner.clone());
                    fresh.tls = true;
                    fresh.lease = Some(self.lease);
                    match self.client.register(fresh).await {
                        Ok(_) => keep.push(route),
                        Err(error) => {
                            eprintln!("barge: {error}");
                        }
                    }
                }
                Err(error) => {
                    eprintln!("barge: gateway renewal for {} failed: {error}", route.name);
                    keep.push(route);
                }
            }
        }
        self.routes = keep;
    }

    /// Remove every registered route on exit.
    pub(crate) async fn unregister_all(mut self) {
        for route in &self.routes {
            match self.client.unregister(&route.name, &self.owner).await {
                Ok(_) | Err(GatewayError::NotFound(_)) => {}
                Err(error) if is_no_host(&error) => {}
                Err(error) => {
                    eprintln!(
                        "barge: could not remove gateway route {}: {error}",
                        route.name
                    );
                }
            }
        }
    }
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
        _dir: tempfile::TempDir,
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
            let mut config = Config::private(dir.path()).with_issuer(TestCa::new());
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
                _dir: dir,
                stop: Some(stop),
                task: Some(task),
                endpoints,
            }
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
}
