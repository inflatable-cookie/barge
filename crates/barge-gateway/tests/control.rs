#![expect(
    clippy::unwrap_used,
    reason = "only integration test fixtures use these helpers"
)]

mod common;

use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use barge_gateway::{
    elect, Clock, Election, Endpoints, Error, Owner, Route, TcpAlias, PROTOCOL_VERSION,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UnixStream};
use tokio::sync::Barrier;

use common::{within, Fixture, Running};

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn stopped_socket() -> TcpSocket {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind((LOOPBACK, 0).into()).unwrap();
    socket
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn contenders_elect_one_host_and_use_its_control_socket() {
    let fixture = Fixture::new();
    let barrier = Arc::new(Barrier::new(2));
    let contender = |identity: &'static str| {
        let mut config = fixture.config();
        config.identity = identity.to_owned();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            match elect(config).await.unwrap() {
                Election::Host(host) => Ok::<_, barge_gateway::Client>(Running::start(*host)),
                Election::Client(client) => Err(client),
                _ => unreachable!(),
            }
        })
    };
    let left = contender("left");
    let right = contender("right");
    let (left, right) = within(async { tokio::join!(left, right) }).await;
    let (host, mut client, identity) = match (left.unwrap(), right.unwrap()) {
        (Ok(host), Err(client)) => (host, client, "left"),
        (Err(client), Ok(host)) => (host, client, "right"),
        _ => panic!("exactly one contender must host"),
    };
    let status = client.status().await.unwrap();
    let paths = fixture.config().paths;
    let published: Endpoints =
        serde_json::from_slice(&fs::read(paths.snapshot()).unwrap()).unwrap();
    assert_eq!(published, host.endpoints);
    assert_eq!(status.endpoints, host.endpoints);
    assert_eq!(status.identity, identity);
    assert_eq!(status.protocol_version, PROTOCOL_VERSION);
    assert_eq!(status.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.local_tlds, vec!["test"]);
    assert_eq!(
        fs::metadata(&paths.control).unwrap().permissions().mode() & 0o777,
        0o600
    );
    host.stop().await;
    assert!(!paths.snapshot().exists());
    assert!(!paths.control.exists());
}

#[tokio::test]
async fn incompatible_client_gets_host_version_and_cannot_send_operations() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut peer = UnixStream::connect(&host.endpoints.control).await.unwrap();
    let hello = serde_json::to_vec(&serde_json::json!({"version": PROTOCOL_VERSION + 1})).unwrap();
    peer.write_u32(hello.len().try_into().unwrap())
        .await
        .unwrap();
    peer.write_all(&hello).await.unwrap();
    let len = within(peer.read_u32()).await.unwrap();
    let mut answer = vec![0; len as usize];
    within(peer.read_exact(&mut answer)).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&answer).unwrap(),
        serde_json::json!({"version": PROTOCOL_VERSION, "identity": "barge-gateway"}),
    );
    assert_eq!(within(peer.read(&mut answer)).await.unwrap(), 0);
    assert!(host.client().await.list().await.unwrap().is_empty());
    host.stop().await;
}

#[tokio::test]
async fn a_newer_host_gets_a_clear_client_error() {
    // Use a fixture-local fake control peer to exercise the public client's
    // handling of a version that this library cannot start as a real host.
    let fixture = Fixture::new();
    let socket = fixture.config().paths.control;
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let server = async {
        let (mut peer, _) = listener.accept().await.unwrap();
        let size = peer.read_u32().await.unwrap();
        peer.read_exact(&mut vec![0; size as usize]).await.unwrap();
        let hello =
            serde_json::to_vec(&serde_json::json!({"version": PROTOCOL_VERSION + 1})).unwrap();
        peer.write_u32(hello.len().try_into().unwrap())
            .await
            .unwrap();
        peer.write_all(&hello).await.unwrap();
    };
    let (_, result) =
        within(async { tokio::join!(server, barge_gateway::Client::connect(&socket)) }).await;
    assert!(
        matches!(result, Err(Error::Incompatible { client, host }) if client == PROTOCOL_VERSION && host == PROTOCOL_VERSION + 1)
    );
}

#[tokio::test]
async fn registration_decides_takeover_without_reaping_down_targets() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut client = host.client().await;
    let checkout = fixture.root().join("checkout");
    fs::create_dir(&checkout).unwrap();
    let original = Owner::new("tool-a", "worktree").with_checkout(&checkout);
    let foreign = Owner::new("tool-b", "worktree");
    let live = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
    let down = stopped_socket();
    let route = |address: SocketAddr, owner| Route::new("Claim.Test.", address.to_string(), owner);

    let first = client
        .register(route(live.local_addr().unwrap(), original.clone()))
        .await
        .unwrap();
    assert_eq!(first.route.name, "claim.test");
    assert!(matches!(
        client
            .register(route(down.local_addr().unwrap(), foreign.clone()))
            .await,
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(
        client.unregister("claim.test", &foreign).await,
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(
        client
            .renew("claim.test", &foreign, Duration::from_secs(1))
            .await,
        Err(Error::Conflict { .. })
    ));

    // The same claim can replace its live target. Once down, it stays listed
    // until an explicit replacement.
    let down_address = down.local_addr().unwrap();
    drop(down);
    let replaced = client
        .register(route(down_address, original.clone()))
        .await
        .unwrap();
    assert_eq!(client.list().await.unwrap(), vec![replaced]);
    let replacement = client
        .register(route(live.local_addr().unwrap(), foreign.clone()))
        .await
        .unwrap();
    assert_eq!(replacement.route.owner, foreign);
    assert!(client.unregister("claim.test", &foreign).await.unwrap());
    assert!(!client.unregister("claim.test", &foreign).await.unwrap());

    client
        .register(route(live.local_addr().unwrap(), original))
        .await
        .unwrap();
    fs::remove_dir(&checkout).unwrap();
    let replacement = client
        .register(route(live.local_addr().unwrap(), foreign.clone()))
        .await
        .unwrap();
    assert_eq!(replacement.route.owner, foreign);
    host.stop().await;
}

#[tokio::test]
async fn concurrent_live_claims_are_serialized() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let listener = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
    let target = listener.local_addr().unwrap().to_string();
    let mut left = host.client().await;
    let mut right = host.client().await;
    let (a, b) = within(async {
        tokio::join!(
            left.register(Route::new(
                "race.test",
                &target,
                Owner::new("left", "claim")
            )),
            right.register(Route::new(
                "race.test",
                &target,
                Owner::new("right", "claim")
            )),
        )
    })
    .await;
    let won = match (a, b) {
        (Ok(route), Err(Error::Conflict { .. })) | (Err(Error::Conflict { .. }), Ok(route)) => {
            route
        }
        other => panic!("unexpected race result {other:?}"),
    };
    assert_eq!(left.list().await.unwrap(), vec![won]);
    host.stop().await;
}

#[derive(Clone, Debug)]
struct FakeClock(Arc<Mutex<SystemTime>>);

impl FakeClock {
    fn advance(&self, seconds: u64) {
        *self.0.lock().unwrap() += Duration::from_secs(seconds);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

#[tokio::test]
async fn lease_renewal_and_expiry_survive_a_host_restart() {
    let fixture = Fixture::new();
    let clock = FakeClock(Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1000))));
    let host = fixture
        .start(fixture.config().with_clock(clock.clone()))
        .await;
    let mut client = host.client().await;
    let owner = Owner::new("remote", "service");
    let target = stopped_socket().local_addr().unwrap().to_string();
    let mut route = Route::tcp_only(
        "leased.test",
        TcpAlias {
            bind: SocketAddrV4::new(LOOPBACK, 0),
            target: target.clone(),
        },
        owner.clone(),
    );
    route.lease = Some(Duration::from_secs(10));
    let first = client.register(route).await.unwrap();
    assert_eq!(first.expires_at_ms, Some(1_010_000));
    let permanent = client
        .register(Route::new("permanent.test", target, owner.clone()))
        .await
        .unwrap();

    clock.advance(9);
    let renewed = client
        .renew("leased.test", &owner, Duration::from_secs(12))
        .await
        .unwrap();
    assert_eq!(renewed.expires_at_ms, Some(1_021_000));
    host.stop().await;

    clock.advance(1);
    let host = fixture
        .start(fixture.config().with_clock(clock.clone()))
        .await;
    let mut client = host.client().await;
    let live = client.list().await.unwrap();
    assert_eq!(live[0].route, renewed.route);
    assert_eq!(live[0].expires_at_ms, renewed.expires_at_ms);
    assert_eq!(live[1], permanent);
    let alias = live[0].tcp_addr.unwrap();
    assert_eq!(client.status().await.unwrap().stats.tcp_listeners, 1);
    clock.advance(11);
    assert!(matches!(
        client
            .renew("leased.test", &owner, Duration::from_secs(12))
            .await,
        Err(Error::NotFound(_))
    ));
    assert_eq!(client.list().await.unwrap(), vec![permanent.clone()]);
    assert_eq!(client.status().await.unwrap().stats.tcp_listeners, 0);
    assert_eq!(
        TcpStream::connect(alias).await.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    let store = fs::read_to_string(fixture.root().join("routes.json")).unwrap();
    assert!(!store.contains("leased.test"));
    host.stop().await;

    let host = fixture.start(fixture.config().with_clock(clock)).await;
    assert_eq!(host.client().await.list().await.unwrap(), vec![permanent]);
    host.stop().await;
}

#[tokio::test]
async fn private_host_rejects_unsafe_paths_and_recovers_stale_socket() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.dns_bind.set_port(15353);
    assert!(matches!(elect(config).await, Err(Error::Invalid(_))));

    let paths = fixture.config().paths;
    let protected = fixture.root().join("untouched");
    fs::write(&protected, b"existing file").unwrap();
    symlink(&protected, &paths.control).unwrap();
    assert!(matches!(
        elect(fixture.config()).await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(fs::read(&protected).unwrap(), b"existing file");
    fs::remove_file(&paths.control).unwrap();

    let stale = tokio::net::UnixListener::bind(&paths.control).unwrap();
    drop(stale);
    let host = fixture.start(fixture.config()).await;
    assert!(host.client().await.list().await.unwrap().is_empty());
    host.stop().await;

    fs::set_permissions(fixture.root(), fs::Permissions::from_mode(0o755)).unwrap();
    let result = elect(fixture.config()).await;
    assert!(matches!(result, Err(Error::Invalid(_))));
    fs::set_permissions(fixture.root(), fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn a_failed_route_write_keeps_the_previous_publication() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut client = host.client().await;
    let target = stopped_socket().local_addr().unwrap().to_string();
    let store = fixture.root().join("routes.json");
    fs::create_dir(&store).unwrap();
    assert!(matches!(
        client
            .register(Route::new(
                "uncommitted.test",
                &target,
                Owner::new("tool", "claim")
            ))
            .await,
        Err(Error::Remote(_)),
    ));
    assert!(client.list().await.unwrap().is_empty());
    fs::remove_dir(&store).unwrap();
    client
        .register(Route::new(
            "committed.test",
            target,
            Owner::new("tool", "claim"),
        ))
        .await
        .unwrap();
    host.stop().await;
    assert!(fs::read_to_string(store)
        .unwrap()
        .contains("committed.test"));
}

#[tokio::test]
async fn oversized_control_path_is_reported_before_creating_state() {
    let fixture = Fixture::new();
    let root = fixture.root().join("x".repeat(120));
    let config = barge_gateway::Config::private(&root);
    let control = config.paths.control.display().to_string();
    assert!(matches!(elect(config).await, Err(Error::Invalid(message))
        if message.contains(&control) && message.contains("control socket path")));
    assert!(!root.exists());
}

#[tokio::test]
async fn read_only_control_remains_available_when_expiry_cannot_persist() {
    let fixture = Fixture::new();
    let clock = FakeClock(Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1000))));
    let host = fixture
        .start(fixture.config().with_clock(clock.clone()))
        .await;
    let mut client = host.client().await;
    let owner = Owner::new("tool", "service");
    let target = stopped_socket().local_addr().unwrap().to_string();
    let mut route = Route::new("leased.test", target, owner.clone());
    route.lease = Some(Duration::from_secs(1));
    client.register(route).await.unwrap();

    let store = fixture.root().join("routes.json");
    fs::rename(&store, fixture.root().join("saved-routes.json")).unwrap();
    fs::create_dir(&store).unwrap();
    clock.advance(1);
    assert!(matches!(
        client
            .renew("leased.test", &owner, Duration::from_secs(1))
            .await,
        Err(Error::Remote(_))
    ));
    assert!(client.list().await.unwrap().is_empty());
    assert_eq!(client.status().await.unwrap().stats.routes, 0);
    host.stop().await;
}

#[tokio::test]
async fn an_inconclusive_target_probe_preserves_the_owner_claim() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut client = host.client().await;
    // The malformed numeric literal fails address resolution locally.
    let original = client
        .register(Route::new(
            "protected.test",
            "[::invalid]:1234",
            Owner::new("tool", "original"),
        ))
        .await
        .unwrap();
    let listening = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
    let takeover = client
        .register(Route::new(
            "protected.test",
            listening.local_addr().unwrap().to_string(),
            Owner::new("tool", "foreign"),
        ))
        .await;
    assert!(
        matches!(takeover, Err(Error::Conflict { reason, .. }) if reason == "tool: cannot resolve [::invalid]:1234: invalid IPv6 address")
    );
    assert_eq!(client.list().await.unwrap(), vec![original]);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn idle_control_client_reconnects_for_a_lease_renewal() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let owner = Owner::new("tool", "lease");
    let mut client = host.client().await;
    let mut route = Route::new("renew.test", "127.0.0.1:32000", owner.clone());
    route.lease = Some(Duration::from_secs(120));
    let original = client.register(route).await.unwrap();

    tokio::time::advance(Duration::from_secs(61)).await;

    let renewed = client
        .renew("renew.test", &owner, Duration::from_secs(180))
        .await
        .unwrap();
    assert!(renewed.expires_at_ms > original.expires_at_ms);
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn idle_shutdown_counts_only_continuously_empty_time() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.idle_grace = Some(Duration::from_secs(10));
    let host = fixture.start(config).await;
    let mut client = host.client().await;
    let owner = Owner::new("tool", "keep-alive");
    tokio::time::advance(Duration::from_secs(5)).await;
    let mut route = Route::new("idle.test", "127.0.0.1:32000", owner.clone());
    route.lease = Some(Duration::from_secs(60));
    client.register(route).await.unwrap();

    tokio::time::advance(Duration::from_secs(20)).await;
    assert_eq!(client.status().await.unwrap().stats.routes, 1);

    assert!(client.unregister("idle.test", &owner).await.unwrap());
    tokio::time::advance(Duration::from_secs(9)).await;
    assert_eq!(client.status().await.unwrap().stats.routes, 0);
    host.join().await;
    assert!(!fixture.config().paths.control.exists());
}

#[tokio::test]
async fn handoff_refuses_an_older_requester_and_keeps_serving() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut peer = UnixStream::connect(&host.endpoints.control).await.unwrap();
    let hello = serde_json::to_vec(&serde_json::json!({
        "version": PROTOCOL_VERSION - 1,
        "replace": true
    }))
    .unwrap();
    peer.write_u32(hello.len().try_into().unwrap())
        .await
        .unwrap();
    peer.write_all(&hello).await.unwrap();
    let size = within(peer.read_u32()).await.unwrap();
    let mut answer = vec![0; size as usize];
    peer.read_exact(&mut answer).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&answer).unwrap(),
        serde_json::json!({"version": PROTOCOL_VERSION, "identity": "barge-gateway"})
    );
    assert_eq!(within(peer.read(&mut [0])).await.unwrap(), 0);
    assert_eq!(
        host.client().await.status().await.unwrap().endpoints,
        host.endpoints
    );
    host.stop().await;
}

#[tokio::test]
async fn takeover_of_tcp_only_routes_probes_only_the_alias_target() {
    let fixture = Fixture::new();
    let host = fixture.start(fixture.config()).await;
    let mut client = host.client().await;
    let stopped = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
    let stopped_addr = stopped.local_addr().unwrap();
    let live = TcpListener::bind((LOOPBACK, 0)).await.unwrap();
    let name = "tcp-only.test";
    let alias = |addr: SocketAddr, token: &str| {
        Route::tcp_only(
            name,
            TcpAlias {
                bind: SocketAddrV4::new(LOOPBACK, 0),
                target: addr.to_string(),
            },
            Owner::new("tool", token),
        )
    };
    client.register(alias(stopped_addr, "old")).await.unwrap();
    drop(stopped);
    let replaced = client
        .register(alias(live.local_addr().unwrap(), "new"))
        .await
        .unwrap();
    assert!(replaced.route.upstream.is_none());
    let error = client
        .register(alias(stopped_addr, "old"))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Conflict { reason, .. } if reason.contains("is listening")));
    host.stop().await;
}

#[tokio::test]
async fn control_shutdown_requires_the_named_host_and_its_opt_in() {
    let fixture = Fixture::new();
    let mut config = fixture.config();
    config.identity = "effigy".to_owned();
    let other = fixture.start(config).await;
    let mut client = other.client().await;
    let error = client.stop("barge").await.unwrap_err();
    assert!(error.to_string().contains("gateway is hosted by effigy"));
    assert!(client
        .stop("effigy")
        .await
        .unwrap_err()
        .to_string()
        .contains("does not accept shutdown"));
    assert_eq!(client.status().await.unwrap().identity, "effigy");
    other.stop().await;

    let mut config = fixture.config();
    config.identity = "barge".to_owned();
    config.control_shutdown = true;
    let owned = fixture.start(config).await;
    let control = owned.endpoints.control.clone();
    owned.client().await.stop("barge").await.unwrap();
    owned.join().await;
    assert!(!control.exists());
}
