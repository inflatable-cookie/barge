#![expect(
    clippy::unwrap_used,
    reason = "only integration test fixtures use these helpers"
)]

mod common;

use std::convert::Infallible;
use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use barge_gateway::{
    Certificate, CertificateIssuer, Error, HandoffError, Owner, Route, Status, TcpAlias,
};
use hickory_proto::op::{Message, Query, ResponseCode};
use hickory_proto::rr::{rdata::A, Name, RData, RecordType};
use hickory_proto::serialize::binary::{BinDecodable, BinEncodable};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::{self, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsConnector;

use common::{within, Fixture};

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

struct Upstream {
    address: SocketAddr,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Upstream {
    async fn http(label: &'static str) -> Self {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    Some(result) = clients.join_next(), if !clients.is_empty() => result.unwrap(),
                    result = listener.accept() => {
                        let (stream, _) = result.unwrap();
                        count.fetch_add(1, Relaxed);
                        clients.spawn(async move {
                            let service = service_fn(|mut req: Request<hyper::body::Incoming>| async move {
                                assert!(!req.headers().contains_key("x-hop"));
                                match req.uri().path() {
                                    "/websocket" => {
                                        assert_eq!(req.headers()[header::UPGRADE], "websocket");
                                        assert_eq!(req.headers()["sec-websocket-key"], WS_KEY);
                                        let upgrade = hyper::upgrade::on(&mut req);
                                        tokio::spawn(async move {
                                            // A masked browser text frame with one byte of payload.
                                            let mut io = TokioIo::new(upgrade.await.unwrap());
                                            let mut frame = [0; 7];
                                            io.read_exact(&mut frame).await.unwrap();
                                            assert_eq!(frame, [0x81, 0x81, 1, 2, 3, 4, b'x' ^ 1]);
                                            io.write_all(&[0x81, 1, b'x']).await.unwrap();
                                            assert_eq!(io.read(&mut frame).await.unwrap(), 0);
                                        });
                                        Ok::<_, Infallible>(Response::builder()
                                            .status(StatusCode::SWITCHING_PROTOCOLS)
                                            .header(header::CONNECTION, "upgrade")
                                            .header(header::UPGRADE, "websocket")
                                            .header("sec-websocket-accept", WS_ACCEPT)
                                            .body(Full::new(Bytes::new())).unwrap())
                                    }
                                    "/echo" => {
                                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                                        Ok(Response::new(Full::new(bytes)))
                                    }
                                    "/close" => Ok(Response::builder()
                                        .header(header::CONNECTION, "close")
                                        .body(Full::new(Bytes::from_static(label.as_bytes()))).unwrap()),
                                    _ => {
                                        let proto = req.headers()["x-forwarded-proto"].to_str().unwrap();
                                        let host = req.headers()[header::HOST].to_str().unwrap();
                                        let path = req.uri().path_and_query().unwrap();
                                        let value = format!("{label} {proto} {host} {path}");
                                        let mut response = Response::new(Full::new(Bytes::from(value)));
                                        response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("x-hop"));
                                        response.headers_mut().insert("x-hop", HeaderValue::from_static("private"));
                                        Ok(response)
                                    }
                                }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service).with_upgrades().await;
                        });
                    }
                }
            }
        });
        Self {
            address,
            connections,
            task,
        }
    }

    async fn tcp(reply: u8) -> Self {
        let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    Some(result) = clients.join_next(), if !clients.is_empty() => result.unwrap(),
                    connection = listener.accept() => {
                        let (mut stream, _) = connection.unwrap();
                        clients.spawn(async move {
                            while let Ok(byte) = stream.read_u8().await {
                                assert_eq!(byte, b'?');
                                stream.write_u8(reply).await.unwrap();
                            }
                        });
                    }
                }
            }
        });
        Self {
            address,
            connections,
            task,
        }
    }
}

fn request(address: SocketAddr, host: &str, path: &str, body: Bytes) -> Request<Full<Bytes>> {
    Request::builder()
        .method(if body.is_empty() {
            Method::GET
        } else {
            Method::POST
        })
        .uri(format!("http://{address}{path}"))
        .header(header::HOST, host)
        .header(header::CONNECTION, "x-hop")
        .header("x-hop", "private")
        .body(Full::new(body))
        .unwrap()
}

fn http_client() -> Client<HttpConnector, Full<Bytes>> {
    Client::builder(TokioExecutor::new()).build_http()
}

#[tokio::test]
async fn http_streams_pools_and_uses_a_new_upstream_after_replacement() {
    let fixture = Fixture::new();
    let first = Upstream::http("first").await;
    let second = Upstream::http("second").await;
    let mut config = fixture.config();
    config.status_prefix = Some("/_gateway".to_owned());
    let host = fixture.start(config).await;
    let mut control = host.client().await;
    let owner = Owner::new("tool", "project");
    let name = "app.test";
    control
        .register(Route::new(name, first.address.to_string(), owner.clone()))
        .await
        .unwrap();
    let client = http_client();
    let addr = host.endpoints.http;

    for _ in 0..3 {
        let response =
            within(client.request(request(addr, "APP.test:80", "/get?q=2", Bytes::new())))
                .await
                .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("x-hop"));
        assert_eq!(
            within(response.into_body().collect())
                .await
                .unwrap()
                .to_bytes(),
            "first http APP.test:80 /get?q=2"
        );
    }
    assert_eq!(
        first.connections.load(Relaxed),
        1,
        "reuses an HTTP/1 connection"
    );

    for _ in 0..2 {
        let response = within(client.request(request(addr, name, "/close", Bytes::new())))
            .await
            .unwrap();
        assert_eq!(
            within(response.into_body().collect())
                .await
                .unwrap()
                .to_bytes(),
            "first"
        );
    }
    assert_eq!(
        first.connections.load(Relaxed),
        2,
        "opens a fresh connection after upstream closes"
    );

    let mut requests = JoinSet::new();
    for n in 0..4 {
        let client = client.clone();
        requests.spawn(async move {
            let body = Bytes::from(vec![n; 1024 * 1024]);
            let response = client
                .request(request(addr, name, "/echo", body.clone()))
                .await
                .unwrap();
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
        });
    }
    within(async {
        while let Some(result) = requests.join_next().await {
            result.unwrap();
        }
    })
    .await;

    control
        .register(Route::new(
            name,
            format!("localhost:{}", second.address.port()),
            owner,
        ))
        .await
        .unwrap();
    let response = within(client.request(request(addr, name, "/changed", Bytes::new())))
        .await
        .unwrap();
    assert_eq!(
        within(response.into_body().collect())
            .await
            .unwrap()
            .to_bytes(),
        "second http app.test /changed"
    );
    let status = within(client.request(request(addr, name, "/_gateway/status", Bytes::new())))
        .await
        .unwrap();
    let body = within(status.into_body().collect())
        .await
        .unwrap()
        .to_bytes();
    let status: Status = serde_json::from_slice(&body).unwrap();
    assert_eq!(status.endpoints, host.endpoints);
    assert_eq!(status.stats.routes, 1);
    assert_eq!(status.stats.proxied_requests, 10);
    let prefix_sibling =
        within(client.request(request(addr, name, "/_gateway-other", Bytes::new())))
            .await
            .unwrap();
    assert_eq!(prefix_sibling.status(), StatusCode::OK);
    host.stop().await;
}

#[tokio::test]
async fn forwards_websocket_upgrade_and_bidirectional_frames() {
    let fixture = Fixture::new();
    let upstream = Upstream::http("ws").await;
    let host = fixture.start(fixture.config()).await;
    let mut control = host.client().await;
    control
        .register(Route::new(
            "hmr.test",
            upstream.address.to_string(),
            Owner::new("tool", "project"),
        ))
        .await
        .unwrap();

    let mut socket = TcpStream::connect(host.endpoints.http).await.unwrap();
    let upgrade = format!(
        "GET /websocket HTTP/1.1\r\nHost: hmr.test\r\nConnection: keep-alive, Upgrade, x-hop\r\nUpgrade: websocket\r\nX-Hop: private\r\nSec-WebSocket-Key: {WS_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    socket.write_all(upgrade.as_bytes()).await.unwrap();
    let headers = within(async {
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") && headers.len() < 4096 {
            headers.push(socket.read_u8().await.unwrap());
        }
        String::from_utf8(headers).unwrap()
    })
    .await;
    assert!(headers.starts_with("HTTP/1.1 101 "), "{headers}");
    assert!(headers.contains(WS_ACCEPT));
    socket
        .write_all(&[0x81, 0x81, 1, 2, 3, 4, b'x' ^ 1])
        .await
        .unwrap();
    let mut frame = [0; 3];
    within(socket.read_exact(&mut frame)).await.unwrap();
    assert_eq!(frame, [0x81, 1, b'x']);
    assert_eq!(control.status().await.unwrap().stats.websocket_upgrades, 1);
    // Shutdown also closes upgraded sockets even if the browser is still connected.
    host.stop().await;
    assert_eq!(within(socket.read(&mut frame)).await.unwrap(), 0);
}

#[derive(Clone)]
struct TestCa {
    issuer: Arc<CertifiedIssuer<'static, KeyPair>>,
    issued: Arc<AtomicUsize>,
}

impl std::fmt::Debug for TestCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestCa").finish_non_exhaustive()
    }
}

impl TestCa {
    fn new() -> Self {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        Self {
            issuer: Arc::new(
                CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap(),
            ),
            issued: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn connector(&self) -> TlsConnector {
        let mut roots = RootCertStore::empty();
        roots.add(self.issuer.der().clone()).unwrap();
        let config = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    }
}

impl CertificateIssuer for TestCa {
    fn trust_anchor(&self) -> io::Result<Option<rustls::pki_types::CertificateDer<'static>>> {
        Ok(Some(self.issuer.der().clone()))
    }

    fn issue(&self, name: &str) -> io::Result<Certificate> {
        self.issued.fetch_add(1, Relaxed);
        let key = KeyPair::generate().map_err(io::Error::other)?;
        let certificate = CertificateParams::new(vec![name.to_owned()])
            .map_err(io::Error::other)?
            .signed_by(&key, &self.issuer)
            .map_err(io::Error::other)?;
        Ok(Certificate::from_pem(
            certificate.pem().into_bytes(),
            key.serialize_pem().into_bytes(),
        ))
    }
}

async fn tls_get(connector: &TlsConnector, address: SocketAddr, name: &str) -> (Vec<u8>, Bytes) {
    let stream = TcpStream::connect(address).await.unwrap();
    let name_for_tls = ServerName::try_from(name.to_owned()).unwrap();
    let stream = within(connector.connect(name_for_tls, stream))
        .await
        .unwrap();
    let cert = stream.get_ref().1.peer_certificates().unwrap()[0]
        .as_ref()
        .to_owned();
    let (mut sender, driver) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    let driver = tokio::spawn(driver);
    let request = Request::builder()
        .uri("/")
        .header(header::HOST, name)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let response = within(sender.send_request(request)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = within(response.into_body().collect())
        .await
        .unwrap()
        .to_bytes();
    drop(sender);
    within(driver).await.unwrap().unwrap();
    (cert, body)
}

#[tokio::test]
async fn restart_with_a_different_ca_refreshes_a_cached_leaf() {
    let fixture = Fixture::new();
    let upstream = Upstream::http("ready").await;
    let old = TestCa::new();
    let host = fixture
        .start(fixture.config().with_issuer(old.clone()))
        .await;
    let mut route = Route::new(
        "app.test",
        upstream.address.to_string(),
        Owner::new("fixture", "app"),
    );
    route.tls = true;
    host.client().await.register(route).await.unwrap();
    let (old_leaf, _) = tls_get(&old.connector(), host.endpoints.https, "app.test").await;
    host.stop().await;

    let adopted = TestCa::new();
    let host = fixture
        .start(fixture.config().with_issuer(adopted.clone()))
        .await;
    let (new_leaf, _) = tls_get(&adopted.connector(), host.endpoints.https, "app.test").await;
    assert_ne!(new_leaf, old_leaf);
    assert_eq!(adopted.issued.load(Relaxed), 1);
    host.stop().await;
}

/// A clock frozen in the past, as when `now` is sampled before a slow issuer runs.
#[derive(Debug)]
struct BehindClock(SystemTime);

impl barge_gateway::Clock for BehindClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

/// Issues certificates valid only from the real issue time, like mkcert.
#[derive(Clone, Debug)]
struct FreshCa(TestCa);

impl CertificateIssuer for FreshCa {
    fn trust_anchor(&self) -> io::Result<Option<rustls::pki_types::CertificateDer<'static>>> {
        self.0.trust_anchor()
    }

    fn issue(&self, name: &str) -> io::Result<Certificate> {
        let key = KeyPair::generate().map_err(io::Error::other)?;
        let mut params = CertificateParams::new(vec![name.to_owned()]).map_err(io::Error::other)?;
        params.not_before = time::OffsetDateTime::now_utc();
        let certificate = params
            .signed_by(&key, &self.0.issuer)
            .map_err(io::Error::other)?;
        Ok(Certificate::from_pem(
            certificate.pem().into_bytes(),
            key.serialize_pem().into_bytes(),
        ))
    }
}

#[tokio::test]
async fn accepts_a_certificate_issued_after_the_registration_clock() {
    let fixture = Fixture::new();
    let ca = FreshCa(TestCa::new());
    let connector = ca.0.connector();
    let upstream = Upstream::http("fresh").await;
    let behind = SystemTime::now() - Duration::from_secs(60);
    let host = fixture
        .start(
            fixture
                .config()
                .with_issuer(ca.clone())
                .with_clock(BehindClock(behind)),
        )
        .await;
    let mut route = Route::new(
        "fresh.test",
        upstream.address.to_string(),
        Owner::new("tool", "checkout"),
    );
    route.tls = true;
    host.client().await.register(route).await.unwrap();
    let (_, body) = tls_get(&connector, host.endpoints.https, "fresh.test").await;
    assert!(!body.is_empty());
    host.stop().await;
}

#[tokio::test]
async fn issues_per_name_sni_certs_and_only_prunes_old_orphans() {
    let fixture = Fixture::new();
    let ca = TestCa::new();
    let connector = ca.connector();
    let upstream = Upstream::http("tls").await;
    let host = fixture
        .start(fixture.config().with_issuer(ca.clone()))
        .await;
    let owner = Owner::new("tool", "checkout");
    let mut control = host.client().await;
    let route = |name| {
        let mut route = Route::new(name, upstream.address.to_string(), owner.clone());
        route.tls = true;
        route
    };
    for name in ["first.test", "second.test", "orphan.test", "recent.test"] {
        control.register(route(name)).await.unwrap();
    }
    let http = http_client();
    let redirect = within(http.request(request(
        host.endpoints.http,
        "first.test",
        "/dev?hmr=1",
        Bytes::new(),
    )))
    .await
    .unwrap();
    assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        redirect.headers()[header::LOCATION],
        format!(
            "https://first.test:{}/dev?hmr=1",
            host.endpoints.https.port()
        )
    );
    let (first, body) = tls_get(&connector, host.endpoints.https, "first.test").await;
    assert_eq!(body, "tls https first.test /");
    let (second, body) = tls_get(&connector, host.endpoints.https, "second.test").await;
    assert_eq!(body, "tls https second.test /");
    assert_ne!(first, second);
    let stranger = TcpStream::connect(host.endpoints.https).await.unwrap();
    assert!(
        within(connector.connect(ServerName::try_from("unknown.test").unwrap(), stranger))
            .await
            .is_err()
    );
    assert_eq!(ca.issued.load(Relaxed), 4);
    assert_eq!(control.status().await.unwrap().stats.tls_routes, 4);
    for name in ["orphan.test", "recent.test"] {
        assert!(control.unregister(name, &owner).await.unwrap());
    }
    let mut plain = route("second.test");
    plain.tls = false;
    control.register(plain).await.unwrap();

    let certs = fixture.root().join("certs");
    for name in ["first.test", "second.test", "orphan.test"] {
        File::open(certs.join(format!("c-{name}")))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
    }
    assert!(
        certs.join("c-orphan.test").exists(),
        "withdraw leaves the cache in place"
    );
    host.stop().await;

    let mut config = fixture.config().with_issuer(ca.clone());
    config.orphan_cert_age = Duration::from_secs(3600);
    let host = fixture.start(config).await;
    assert!(certs.join("c-first.test").exists());
    assert!(
        certs.join("c-second.test").exists(),
        "a named certificate stays even if TLS is off"
    );
    assert!(certs.join("c-recent.test").exists());
    assert!(!certs.join("c-orphan.test").exists());
    let (restored, _) = tls_get(&connector, host.endpoints.https, "first.test").await;
    assert_eq!(restored, first);
    assert_eq!(ca.issued.load(Relaxed), 4);
    host.stop().await;
}

async fn dns_query(address: SocketAddr, name: &str, record_type: RecordType) -> Message {
    let udp = UdpSocket::bind((LOOPBACK, 0)).await.unwrap();
    udp.connect(address).await.unwrap();
    let mut query = Message::query();
    query.metadata.id = 123;
    query.metadata.recursion_desired = true;
    query.add_query(Query::query(Name::from_ascii(name).unwrap(), record_type));
    udp.send(&query.to_bytes().unwrap()).await.unwrap();
    let mut buf = [0; 512];
    let size = within(udp.recv(&mut buf)).await.unwrap();
    let response = Message::from_bytes(&buf[..size]).unwrap();
    assert_eq!(response.metadata.id, 123);
    assert_eq!(response.queries, query.queries);
    assert!(response.metadata.recursion_desired);
    assert!(!response.metadata.recursion_available);
    response
}

#[tokio::test]
async fn dns_and_tcp_alias_follow_route_changes() {
    let fixture = Fixture::new();
    let first = Upstream::tcp(b'a').await;
    let second = Upstream::tcp(b'b').await;
    let name = "service.lan.invalid.";
    let mut config = fixture.config();
    config.local_tlds = ["test", "devbox", "DEV.service.invalid."]
        .map(str::to_owned)
        .to_vec();
    let host = fixture.start(config).await;
    let addr = host.endpoints.dns;
    for name in [
        "no-route.test.",
        "other.devbox.",
        "dev.service.invalid.",
        "app.dev.service.invalid.",
    ] {
        let response = dns_query(addr, name, RecordType::A).await;
        assert_eq!(response.metadata.response_code, ResponseCode::NoError);
        assert_eq!(response.answers[0].data, RData::A(A(LOOPBACK)));
    }
    assert_eq!(
        dns_query(addr, name, RecordType::A)
            .await
            .metadata
            .response_code,
        ResponseCode::Refused
    );
    let similar = dns_query(addr, "baddev.service.invalid.", RecordType::A).await;
    assert_eq!(similar.metadata.response_code, ResponseCode::Refused);

    let mut client = host.client().await;
    let owner = Owner::new("tool", "project");
    let route = |target: SocketAddr| {
        Route::tcp_only(
            name,
            TcpAlias {
                bind: SocketAddrV4::new(LOOPBACK, 0),
                target: target.to_string(),
            },
            owner.clone(),
        )
    };
    let entry = client.register(route(first.address)).await.unwrap();
    let alias = entry.tcp_addr.unwrap();
    assert!(entry.route.upstream.is_none());
    let response =
        within(http_client().request(request(host.endpoints.http, name, "/", Bytes::new())))
            .await
            .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let mut shared = route(second.address);
    shared.name = "other-alias.test".to_owned();
    let other_alias = client.register(shared).await.unwrap().tcp_addr.unwrap();
    assert_eq!(other_alias.ip(), alias.ip());
    assert_ne!(other_alias.port(), alias.port());
    assert!(client.unregister("other-alias.test", &owner).await.unwrap());

    let mut tls_without_http = route(first.address);
    tls_without_http.tls = true;
    assert!(matches!(
        client.register(tls_without_http).await,
        Err(Error::Invalid(message)) if message.contains("TLS routes need an HTTP upstream")
    ));
    let mut missing_targets = route(first.address);
    missing_targets.tcp = None;
    assert!(matches!(
        client.register(missing_targets).await,
        Err(Error::Invalid(message)) if message.contains("needs an HTTP upstream or a TCP alias")
    ));
    let response = dns_query(addr, name, RecordType::A).await;
    assert_eq!(response.answers[0].data, RData::A(A(*alias.ip())));
    assert_eq!(response.answers[0].ttl, 1);
    let response = dns_query(addr, name, RecordType::AAAA).await;
    assert_eq!(response.metadata.response_code, ResponseCode::NoError);
    assert!(response.answers.is_empty());

    let exchange = |expected| async move {
        let mut stream = TcpStream::connect(alias).await.unwrap();
        stream.write_all(b"?").await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), expected);
    };
    within(exchange(b'a')).await;
    let updated = client.register(route(second.address)).await.unwrap();
    assert_eq!(updated.tcp_addr, Some(alias));
    within(exchange(b'b')).await;
    assert_eq!(client.status().await.unwrap().stats.tcp_listeners, 1);

    assert!(client.unregister(name, &owner).await.unwrap());
    assert_eq!(
        TcpStream::connect(alias).await.unwrap_err().kind(),
        io::ErrorKind::ConnectionRefused
    );
    assert_eq!(
        dns_query(addr, name, RecordType::A)
            .await
            .metadata
            .response_code,
        ResponseCode::Refused
    );
    assert_eq!(client.status().await.unwrap().stats.tcp_listeners, 0);
    host.stop().await;
}

#[tokio::test]
async fn a_failed_certificate_issue_keeps_the_existing_route() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut control = host.client().await;
    let upstream = Upstream::http("plain").await;
    let mut route = Route::new(
        "plain.test",
        upstream.address.to_string(),
        Owner::new("tool", "owner"),
    );
    let entry = control.register(route.clone()).await.unwrap();
    route.tls = true;
    assert!(matches!(
        control.register(route).await,
        Err(Error::Certificate { .. })
    ));
    assert_eq!(control.list().await.unwrap(), vec![entry]);
    assert!(fs::read_dir(fixture.root().join("certs"))
        .unwrap()
        .next()
        .is_none());
    host.stop().await;
}

#[derive(Debug)]
struct FailingIssuer {
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    fail: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl CertificateIssuer for FailingIssuer {
    fn issue(&self, _: &str) -> io::Result<Certificate> {
        self.entered
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        self.fail
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .blocking_recv()
            .unwrap();
        Err(io::Error::other(
            "fixture rejected the successor certificate",
        ))
    }
}

async fn tcp_round_trip(stream: &mut TcpStream) {
    within(stream.write_u8(b'?')).await.unwrap();
    assert_eq!(within(stream.read_u8()).await.unwrap(), b'x');
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_hosts_keep_traffic_live_across_failed_and_successful_handoffs() {
    use barge_gateway::{elect, elect_replacing, Election};
    use common::Running;
    use tokio::sync::{oneshot, watch};

    let fixture = Fixture::new();
    let issuer = TestCa::new();
    let connector = issuer.connector();
    let mut config = fixture.config().with_issuer(issuer.clone());
    config.identity = "old".to_owned();
    let old = fixture.start(config).await;
    let endpoints = old.endpoints.clone();
    let name = "upgrade.test";
    let upstream = Upstream::http("upgrade").await;
    let tcp = Upstream::tcp(b'x').await;
    let owner = Owner::new("tool", "upgrade");
    let mut route = Route::new(name, upstream.address.to_string(), owner.clone());
    route.tls = true;
    let mut control = old.client().await;
    control.register(route).await.unwrap();
    let alias = control
        .register(Route::tcp_only(
            "tcp.test",
            TcpAlias {
                bind: SocketAddrV4::new(LOOPBACK, 0),
                target: tcp.address.to_string(),
            },
            owner.clone(),
        ))
        .await
        .unwrap()
        .tcp_addr
        .unwrap();
    let (cert, _) = tls_get(&connector, endpoints.https, name).await;
    let mut established = within(TcpStream::connect(alias)).await.unwrap();
    tcp_round_trip(&mut established).await;

    let (progress, mut probes) = watch::channel(0);
    let (finished, mut done) = oneshot::channel();
    let probe = tokio::spawn({
        let endpoints = endpoints.clone();
        async move {
            let mut iterations = 0;
            loop {
                let dns = dns_query(endpoints.dns, "upgrade.test.", RecordType::A).await;
                assert_eq!(dns.answers.len(), 1);
                let (served_cert, body) = tls_get(&connector, endpoints.https, name).await;
                assert_eq!(served_cert, cert);
                assert_eq!(body, "upgrade https upgrade.test /");
                let response = http_client()
                    .request(request(endpoints.http, name, "/", Bytes::new()))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
                let mut socket = within(TcpStream::connect(alias)).await.unwrap();
                tcp_round_trip(&mut socket).await;
                iterations += 1;
                progress.send_replace(iterations);
                if done.try_recv().is_ok() {
                    return iterations;
                }
            }
        }
    });
    within(probes.wait_for(|&iterations| iterations > 0))
        .await
        .unwrap();

    // Make the successor issue a certificate instead of reusing the cache.
    // Hold that issuance until all listeners have answered another probe.
    let leaf = fixture.root().join("certs/c-upgrade.test");
    let backup = fixture.root().join("saved-leaf");
    fs::rename(&leaf, &backup).unwrap();
    let (entered, preparing) = oneshot::channel();
    let (fail, release) = oneshot::channel();
    let bad = fixture.config().with_issuer(FailingIssuer {
        entered: std::sync::Mutex::new(Some(entered)),
        fail: std::sync::Mutex::new(Some(release)),
    });
    let attempt = tokio::spawn(elect_replacing(bad, Some("old")));
    within(preparing).await.unwrap();
    let before = *probes.borrow_and_update();
    within(probes.wait_for(|&iterations| iterations > before))
        .await
        .unwrap();
    fail.send(()).unwrap();
    assert!(matches!(
        within(attempt).await.unwrap(),
        Err(Error::Certificate { name, .. }) if name == "upgrade.test"
    ));
    fs::rename(&backup, &leaf).unwrap();
    assert_eq!(control.status().await.unwrap().identity, "old");
    control
        .renew("tcp.test", &owner, Duration::from_secs(60))
        .await
        .unwrap();

    // Force a failure at the last publication step, after TLS and aliases
    // have been prepared, then restore the original discovery snapshot.
    let snapshot = fixture.config().paths.snapshot();
    let backup = fixture.root().join("saved-snapshot");
    fs::rename(&snapshot, &backup).unwrap();
    fs::create_dir(&snapshot).unwrap();
    assert!(matches!(
        within(elect_replacing(fixture.config(), Some("old"))).await,
        Err(Error::Io(_))
    ));
    fs::remove_dir(&snapshot).unwrap();
    fs::rename(&backup, &snapshot).unwrap();
    assert_eq!(control.status().await.unwrap().identity, "old");

    let mut config = fixture.config().with_issuer(issuer);
    config.identity = "new".to_owned();
    let Election::Host(new) = within(elect_replacing(config, Some("old"))).await.unwrap() else {
        unreachable!("an explicit handoff elects the successor")
    };
    let new = Running::start(*new);
    let mut control = new.client().await;
    let status = control.status().await.unwrap();
    assert_eq!(status.identity, "new");
    assert_eq!(status.endpoints, endpoints);
    assert_eq!(status.stats.routes, 2);
    assert_eq!(status.stats.tcp_listeners, 1);
    assert_eq!(
        control
            .list()
            .await
            .unwrap()
            .into_iter()
            .find_map(|entry| entry.tcp_addr),
        Some(alias)
    );
    assert!(matches!(
        within(elect(fixture.config())).await.unwrap(),
        Election::Client(_)
    ));
    tcp_round_trip(&mut established).await;
    drop(established);

    let before = *probes.borrow_and_update();
    within(probes.wait_for(|&iterations| iterations > before))
        .await
        .unwrap();
    finished.send(()).unwrap();
    within(probe).await.unwrap();
    old.join().await;
    new.stop().await;
    assert!(!endpoints.control.exists());
    assert!(!snapshot.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_refuses_a_donor_that_changed_after_the_precheck() {
    use barge_gateway::elect_replacing;

    let fixture = Fixture::new();
    let mut first = fixture.config();
    first.identity = "old".to_owned();
    let old = fixture.start(first).await;
    // The caller observes the live donor before replacing.
    let observed = old.client().await.status().await.unwrap().identity;
    assert_eq!(observed, "old");
    old.stop().await;
    // A different host starts on the same state directory after the pre-check.
    let mut second = fixture.config();
    second.identity = "new".to_owned();
    let new = fixture.start(second).await;
    let mut successor = fixture.config();
    successor.identity = "next".to_owned();
    let error = within(elect_replacing(successor, Some(&observed)))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            Error::Handoff(HandoffError::DonorChanged { ref expected, ref actual })
                if expected == "old" && actual.as_deref() == Some("new")
        ),
        "unexpected error: {error:?}"
    );
    // The new donor keeps serving; nothing was displaced.
    assert_eq!(new.client().await.status().await.unwrap().identity, "new");
    new.stop().await;
}
