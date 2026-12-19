//! The daemon over real loopback HTTP.
//!
//! Each test binds `127.0.0.1:0`, so nothing touches a tailnet, a real D-Bus or
//! logind. The caller's identity, power backend, network interface, mDNS
//! advertiser and desktop notifier are fakes; the client is the one `barge`
//! ships, so the pair is exercised together.

// An integration test target is its own crate, and its fixture helpers are not
// inside a `#[test]` function, where `clippy.toml` grants the exception. Tests
// may unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use barge_machine::daemon::with_loopback_completion;
use barge_machine::{
    auth, parse_public_key, DaemonClient, KeyPair, Machine, PairRole, PairStatus, Pending,
    PowerActionKind, PowerState, State, CANCEL_RESULT_SCHEMA, DAEMON_ERROR_SCHEMA,
    POWER_RESULT_SCHEMA, STATE_SCHEMA,
};
use barged::{
    ActionCallback, Allowlist, Clock, Config, ControlConfig, Daemon, InterfaceInfo, MdnsAdvertiser,
    MdnsRegistration, NetworkLookup, PairAction, PairNotification, PairOutcome, PairingNotifier,
    PeerError, PeerLookup, PeerNode, PowerBackend, PowerController, Result, ServiceAdvertisement,
    TailnetSelf, TailnetStatus, Timing, PAIR_TTL_MS,
};

#[derive(Debug, Default)]
struct RecordingBackend {
    calls: Mutex<Vec<PowerActionKind>>,
    unsupported: bool,
}

impl PowerBackend for RecordingBackend {
    fn supported(&self) -> bool {
        !self.unsupported
    }

    fn perform(&self, action: PowerActionKind) -> Result<Box<dyn barged::PowerTransition>> {
        self.calls.lock().unwrap().push(action);
        Ok(Box::new(barged::Settled))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> Result<barged::IdleInhibitor> {
        Err(barged::Error::new("this fake takes no sleep lock"))
    }
}

impl RecordingBackend {
    fn called(&self) -> Vec<PowerActionKind> {
        self.calls.lock().unwrap().clone()
    }
}

#[derive(Debug, Default)]
struct FakeClock(Mutex<Option<u64>>);

impl FakeClock {
    fn at(&self, millis: u64) {
        *self.0.lock().unwrap() = Some(millis);
    }
    fn advance(&self, millis: u64) {
        *self
            .0
            .lock()
            .unwrap()
            .as_mut()
            .expect("freeze the clock first") += millis;
    }
    fn follow_system_time(&self) {
        *self.0.lock().unwrap() = None;
    }
    fn now(&self) -> u64 {
        self.0
            .lock()
            .unwrap()
            .unwrap_or_else(|| barged::SystemClock.now_unix_ms())
    }
}

impl Clock for FakeClock {
    fn now_unix_ms(&self) -> u64 {
        self.now()
    }
}

#[derive(Debug)]
struct FixedLookup(Option<PeerNode>);

impl PeerLookup for FixedLookup {
    fn identify(&self, _peer: SocketAddr) -> std::result::Result<PeerNode, PeerError> {
        self.0
            .clone()
            .ok_or_else(|| PeerError::new("no tailnet identity for this peer"))
    }
}

#[derive(Debug)]
struct FakeNetwork(InterfaceInfo);

impl NetworkLookup for FakeNetwork {
    fn interface_for(&self, _ip: IpAddr) -> InterfaceInfo {
        self.0.clone()
    }
}

#[derive(Debug, Default)]
struct FakeMdns {
    advertised: Mutex<Vec<ServiceAdvertisement>>,
    dropped: Arc<AtomicBool>,
    fail: bool,
}

struct FakeRegistration(Arc<AtomicBool>);

impl MdnsRegistration for FakeRegistration {}

impl Drop for FakeRegistration {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl MdnsAdvertiser for FakeMdns {
    fn advertise(&self, service: &ServiceAdvertisement) -> Result<Box<dyn MdnsRegistration>> {
        self.advertised.lock().unwrap().push(service.clone());
        if self.fail {
            return Err(barged::Error::new("Avahi not running"));
        }
        Ok(Box::new(FakeRegistration(Arc::clone(&self.dropped))))
    }
}

#[derive(Default)]
struct FakeNotifier {
    notices: Mutex<Vec<(PairNotification, ActionCallback)>>,
    settled: Mutex<Vec<(String, PairOutcome)>>,
}

impl PairingNotifier for FakeNotifier {
    fn notify(&self, notice: PairNotification, on_action: ActionCallback) {
        self.notices.lock().unwrap().push((notice, on_action));
    }

    fn settle(&self, request_id: &str, outcome: PairOutcome) {
        self.settled
            .lock()
            .unwrap()
            .push((request_id.to_string(), outcome));
    }
}

/// A tailnet status the test controls: `None` is tailscaled not running.
#[derive(Clone, Default)]
struct FakeTailnet(Arc<Mutex<Option<TailnetSelf>>>);

impl FakeTailnet {
    fn up(&self, node: TailnetSelf) {
        *self.0.lock().unwrap() = Some(node);
    }
}

impl TailnetStatus for FakeTailnet {
    fn status(&self) -> Result<TailnetSelf> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| barged::Error::new("tailscaled is not running"))
    }
}

/// This node as the tailnet names it.
fn pc_node() -> TailnetSelf {
    TailnetSelf {
        dns_name: Some("pc.tail1234.ts.net".to_string()),
        ipv4: Some(Ipv4Addr::new(100, 64, 0, 7)),
    }
}

/// Retries at millisecond pace, so a test sees the tailnet side come up.
fn quick_timing() -> Timing {
    Timing {
        first_retry: Duration::from_millis(10),
        cap: Duration::from_millis(40),
        recheck: Duration::from_millis(40),
    }
}

/// A daemon on loopback, its client, its fakes and its stop flag.
struct Harness {
    _temp: barge::testing::TempDir,
    _alias: barge::testing::ShortAlias,
    daemon: Arc<Daemon>,
    client: DaemonClient,
    address: SocketAddr,
    controller: PowerController,
    backend: Arc<RecordingBackend>,
    clock: Arc<FakeClock>,
    allowlist: Allowlist,
    mdns: Arc<FakeMdns>,
    notifier: Arc<FakeNotifier>,
    machine_id: String,
    running: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl Harness {
    fn with_identity(allowlist: &[&str], identity: Option<PeerNode>) -> Self {
        let temp = barge::testing::TempDir::new("barged-harness").unwrap();
        let nodes = allowlist
            .iter()
            .map(|node| format!("{node:?}"))
            .collect::<Vec<_>>()
            .join(",");
        let config = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","allowed_nodes":[{nodes}],"state_dir":{}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        Self::start(temp, config, identity, false, None, Arc::default())
    }

    fn lan(temp: barge::testing::TempDir, config: Config, fail_mdns: bool) -> Self {
        Self::start(temp, config, None, fail_mdns, None, Arc::default())
    }

    /// A combined daemon: LAN on loopback, and a tailnet listener on loopback
    /// that the `tailnet` fake reports. `tailnet_nodes` is the tailnet
    /// allowlist, written as JSON strings.
    fn combined(identity: Option<PeerNode>, tailnet_nodes: &[&str], tailnet: FakeTailnet) -> Self {
        let temp = barge::testing::TempDir::new("barged-combined").unwrap();
        let nodes = tailnet_nodes
            .iter()
            .map(|node| format!("{node:?}"))
            .collect::<Vec<_>>()
            .join(",");
        let config = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","mode":"lan","name":"Linux PC","state_dir":{},"tailscale":{{"listen":"127.0.0.1:0","allowed_nodes":[{nodes}]}}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        Self::start(temp, config, identity, false, Some(tailnet), Arc::default())
    }

    /// Wait until the tailnet listener is up, and return its address.
    fn wait_for_tailnet(&self) -> SocketAddr {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(address) = self.daemon.tailnet_address() {
                return address;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the tailnet listener never came up"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A daemon, as `new` builds it, on a build whose power backend is unavailable.
    fn unsupported_power() -> Self {
        let temp = barge::testing::TempDir::new("barged-unsupported").unwrap();
        let config = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","allowed_nodes":["macbook.tailnet.ts.net"],"state_dir":{}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        let backend = RecordingBackend {
            unsupported: true,
            ..RecordingBackend::default()
        };
        Self::start(
            temp,
            config,
            Some(PeerNode::new("n1", "macbook.tailnet.ts.net")),
            false,
            None,
            Arc::new(backend),
        )
    }

    fn start(
        temp: barge::testing::TempDir,
        mut config: Config,
        identity: Option<PeerNode>,
        fail_mdns: bool,
        tailnet: Option<FakeTailnet>,
        backend: Arc<RecordingBackend>,
    ) -> Self {
        // The control socket goes through a short alias of the fixture, unless
        // the test names its own.
        let alias = temp.short_alias().unwrap();
        config.control.get_or_insert_with(|| ControlConfig {
            socket: Some(alias.child("c.sock")),
            owner: None,
        });
        let clock = Arc::new(FakeClock::default());
        clock.at(1_000_000);
        let performer: Arc<dyn PowerBackend> = backend.clone();
        let controller = PowerController::new(performer, clock.clone());
        let peers: Arc<dyn PeerLookup> = Arc::new(FixedLookup(identity));
        let mdns = Arc::new(FakeMdns {
            fail: fail_mdns,
            ..Default::default()
        });
        let notifier = Arc::new(FakeNotifier::default());
        let network = Arc::new(FakeNetwork(InterfaceInfo {
            interface_found: true,
            broadcast_capable: true,
            mac: Some("aa:bb:cc:dd:ee:ff".to_string()),
            broadcast: Some(Ipv4Addr::new(192, 0, 2, 255)),
            interface_index: Some(2),
            lookup_error: None,
        }));
        let mut built = Daemon::new(&config, controller.clone(), peers, clock.clone())
            .unwrap()
            .with_network(network)
            .with_mdns_and_notifier(mdns.clone(), notifier.clone());
        if let Some(tailnet) = tailnet {
            built = built.with_tailnet(Box::new(tailnet), quick_timing());
        }
        let daemon = Arc::new(built);
        let machine_id = daemon.state_store().machine_id().to_string();
        let listeners = daemon.bind_all().unwrap();
        let address = listeners[0].local_addr().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let serving = Arc::clone(&running);
        let serving_daemon = Arc::clone(&daemon);
        let handle = thread::spawn(move || {
            let served = serving_daemon.serve_all(listeners, &serving);
            assert!(served.is_ok(), "{served:?}");
        });
        Self {
            _temp: temp,
            _alias: alias,
            daemon,
            client: DaemonClient::at(format!("http://{address}")),
            address,
            controller,
            backend,
            clock,
            allowlist: config.allowlist(),
            mdns,
            notifier,
            machine_id,
            running,
            server: Some(handle),
        }
    }

    fn new() -> Self {
        Self::with_identity(
            &["macbook.tailnet.ts.net"],
            Some(PeerNode::new("n1", "macbook.tailnet.ts.net")),
        )
    }

    fn state(&self) -> State {
        self.client.state().unwrap()
    }

    /// The approver on the daemon's own machine, once the daemon serves it.
    fn local(&self) -> DaemonClient {
        let socket = self.daemon.control_socket();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !socket.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the control socket never appeared"
            );
            thread::sleep(Duration::from_millis(10));
        }
        DaemonClient::control(socket)
    }

    /// One raw request, for the cases the typed client cannot express.
    fn raw(&self, request: &str) -> (u16, String) {
        raw_at(self.address, request)
    }
}

fn signed_allow(
    addr: SocketAddr,
    client_id: &str,
    key: &[u8],
    clock: &FakeClock,
    body: &str,
) -> (u16, String) {
    let timestamp = (clock.now() / 1000).to_string();
    let nonce = auth::hex(&auth::random(16).unwrap());
    let sig = auth::sign(
        key,
        "POST",
        "/v1/presence/allow",
        &timestamp,
        &nonce,
        body.as_bytes(),
    )
    .unwrap();
    raw_at(addr, &format!("POST /v1/presence/allow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\nx-barge-client-id: {client_id}\r\nx-barge-timestamp: {timestamp}\r\nx-barge-nonce: {nonce}\r\nx-barge-signature: {sig}\r\n\r\n{body}", body.len()))
}

/// One raw request to `address`, answered as (status, body).
fn raw_at(address: SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap();
    (status, body.to_string())
}

trait DaemonTestExt {
    fn with_mdns_and_notifier(self, mdns: Arc<FakeMdns>, notifier: Arc<FakeNotifier>) -> Self;
}

impl DaemonTestExt for Daemon {
    fn with_mdns_and_notifier(self, mdns: Arc<FakeMdns>, notifier: Arc<FakeNotifier>) -> Self {
        self.with_advertiser(mdns).with_notifier(notifier)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
    }
}

#[test]
fn version_names_the_build_commit_without_a_config() {
    // `--version` runs before any config load, so a missing default config
    // cannot refuse it and the daemon never starts.
    let output = Command::new(env!("CARGO_BIN_EXE_barged"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let prefix = concat!("barged ", env!("CARGO_PKG_VERSION"), " (");
    assert!(
        text.starts_with(prefix) && text.ends_with(')') && text.len() > prefix.len() + 1,
        "{text}"
    );
}

#[test]
fn the_state_endpoint_reports_awake_machine_id_mac_broadcast_and_pending() {
    let harness = Harness::new();
    let state = harness.state();
    assert_eq!(state.schema, STATE_SCHEMA);
    assert_eq!(state.power, PowerState::Awake);
    assert_eq!(state.observed_at_unix_ms, harness.clock.now());
    assert_eq!(state.machine_id, harness.machine_id);
    assert_eq!(state.mac.as_deref(), Some("aa:bb:cc:dd:ee:ff"));
    assert_eq!(state.broadcast, Some(Ipv4Addr::new(192, 0, 2, 255)));
    assert_eq!(state.pending, None);
    assert!(harness
        .allowlist
        .accepts(&PeerNode::new("n1", "macbook.tailnet.ts.net")));
    // Tailscale mode never advertises over mDNS.
    assert!(harness.mdns.advertised.lock().unwrap().is_empty());

    let result = harness.client.power(PowerActionKind::Sleep, 15).unwrap();
    assert_eq!(result.schema, POWER_RESULT_SCHEMA);
    assert_eq!(result.action, PowerActionKind::Sleep);
    assert_eq!(result.deadline_unix_ms, harness.clock.now() + 15_000);

    let state = harness.state();
    assert_eq!(
        state.power,
        PowerState::Awake,
        "still awake while counting down"
    );
    assert_eq!(
        state.pending,
        Some(Pending {
            action: PowerActionKind::Sleep,
            deadline_unix_ms: result.deadline_unix_ms,
        })
    );
}

#[test]
fn a_countdown_fires_the_backend_once_when_its_deadline_passes() {
    let harness = Harness::new();
    harness.client.power(PowerActionKind::Sleep, 15).unwrap();
    harness.clock.advance(14_999);
    assert_eq!(harness.controller.fire_due(), None);
    assert!(harness.backend.called().is_empty());

    harness.clock.advance(1);
    assert_eq!(harness.controller.fire_due(), Some(PowerActionKind::Sleep));
    assert_eq!(harness.backend.called(), vec![PowerActionKind::Sleep]);
    assert_eq!(harness.state().pending, None);
    // Nothing fires twice.
    assert_eq!(harness.controller.fire_due(), None);
    assert_eq!(harness.backend.called(), vec![PowerActionKind::Sleep]);
}

#[test]
fn cancel_before_the_deadline_stops_the_action_and_reports_whether_it_did() {
    let harness = Harness::new();
    harness.client.power(PowerActionKind::Restart, 60).unwrap();
    let cancelled = harness.client.cancel().unwrap();
    assert_eq!(cancelled.schema, CANCEL_RESULT_SCHEMA);
    assert!(cancelled.cancelled);
    harness.clock.advance(120_000);
    assert_eq!(harness.controller.fire_due(), None);
    assert!(harness.backend.called().is_empty());
    assert_eq!(harness.state().pending, None);

    let nothing = harness.client.cancel().unwrap();
    assert!(!nothing.cancelled);
}

#[test]
fn a_second_action_is_refused_while_one_is_pending() {
    let harness = Harness::new();
    harness.client.power(PowerActionKind::Sleep, 15).unwrap();
    let error = harness
        .client
        .power(PowerActionKind::Shutdown, 15)
        .unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(error.message().contains("already pending"), "{error}");
    assert_eq!(
        harness.state().pending.map(|pending| pending.action),
        Some(PowerActionKind::Sleep)
    );
    assert!(harness.backend.called().is_empty());
}

#[test]
fn a_caller_not_on_the_allowlist_is_refused_and_changes_nothing() {
    let harness = Harness::with_identity(
        &["macbook.tailnet.ts.net"],
        Some(PeerNode::new("n9", "intruder.tailnet.ts.net")),
    );
    let error = harness.client.state().unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(
        error.message().contains("is not on the allowlist"),
        "{error}"
    );
    let error = harness
        .client
        .power(PowerActionKind::Shutdown, 0)
        .unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(harness.backend.called().is_empty());

    let (status, body) =
        harness.raw("GET /v1/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert_eq!(status, 403);
    assert!(body.contains(DAEMON_ERROR_SCHEMA), "{body}");
}

#[test]
fn an_unidentifiable_caller_is_refused() {
    let harness = Harness::with_identity(&["n1"], None);
    let error = harness.client.state().unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(
        error.message().contains("cannot identify the caller"),
        "{error}"
    );
}

#[test]
fn the_backend_is_called_with_only_the_three_allowed_actions() {
    let harness = Harness::new();
    for action in [
        PowerActionKind::Sleep,
        PowerActionKind::Restart,
        PowerActionKind::Shutdown,
    ] {
        harness.client.power(action, 0).unwrap();
        assert_eq!(harness.controller.fire_due(), Some(action));
    }
    assert_eq!(
        harness.backend.called(),
        vec![
            PowerActionKind::Sleep,
            PowerActionKind::Restart,
            PowerActionKind::Shutdown
        ]
    );

    // A request body cannot name a method: an action outside the enum, a wrong
    // schema and an over-long delay are all refused before the backend.
    for body in [
        r#"{"schema":"barge.power-request/1","action":"format-disk","delay_s":0}"#,
        r#"{"schema":"barge.power-request/1","action":"sleep","delay_s":100000}"#,
        r#"{"schema":"barge.power-request/2","action":"sleep","delay_s":0}"#,
    ] {
        let request = format!(
            "POST /v1/power HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (status, answer) = harness.raw(&request);
        assert_eq!(status, 400, "{body}");
        assert!(answer.contains(DAEMON_ERROR_SCHEMA), "{answer}");
    }
    assert_eq!(
        harness.backend.called(),
        vec![
            PowerActionKind::Sleep,
            PowerActionKind::Restart,
            PowerActionKind::Shutdown
        ]
    );
}

#[test]
fn power_on_a_build_without_a_backend_is_refused_as_unsupported_before_any_countdown() {
    let harness = Harness::unsupported_power();
    let error = harness.client.power(PowerActionKind::Sleep, 0).unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(error.message().contains("no power backend"), "{error}");
    assert!(harness.controller.pending().is_none());
    assert!(harness.backend.called().is_empty());

    let body = r#"{"schema":"barge.power-request/1","action":"sleep","delay_s":0}"#;
    let (status, answer) = harness.raw(&format!(
        "POST /v1/power HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    assert_eq!(status, 501, "{answer}");
    assert!(answer.contains("\"unsupported\""), "{answer}");

    // State still answers: only the power endpoints are unsupported.
    assert!(harness.client.state().unwrap().pending.is_none());
}

#[test]
fn cancel_on_a_build_without_a_backend_is_refused_as_unsupported_and_runs_nothing() {
    let harness = Harness::unsupported_power();
    let error = harness.client.cancel().unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(error.message().contains("no power backend"), "{error}");

    let body = r#"{"schema":"barge.power-cancel/1"}"#;
    let (status, answer) = harness.raw(&format!(
        "POST /v1/power/cancel HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    assert_eq!(status, 501, "{answer}");
    assert!(answer.contains("\"unsupported\""), "{answer}");

    // Neither refused request reaches the backend or leaves anything pending.
    assert!(harness.controller.pending().is_none());
    assert!(harness.backend.called().is_empty());
}

#[test]
fn unknown_paths_and_methods_answer_with_an_error_document() {
    let harness = Harness::new();
    let (status, body) =
        harness.raw("GET /v1/nothing HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert_eq!(status, 404);
    assert!(body.contains(DAEMON_ERROR_SCHEMA), "{body}");
    let (status, body) = harness.raw(
        "POST /v1/state HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 405);
    assert!(body.contains(DAEMON_ERROR_SCHEMA), "{body}");
}

#[test]
fn a_document_that_is_not_json_is_a_bad_request() {
    let harness = Harness::new();
    let (status, body) = harness.raw(
        "POST /v1/power HTTP/1.1\r\nHost: localhost\r\nContent-Length: 7\r\nConnection: close\r\n\r\nnope!!\n",
    );
    assert_eq!(status, 400);
    assert!(body.contains(DAEMON_ERROR_SCHEMA), "{body}");
    assert!(harness.backend.called().is_empty());
}

#[test]
fn an_absent_daemon_is_unreachable_and_never_read_as_asleep() {
    // Bind and drop a listener: the port is closed but was, briefly, real.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let error = DaemonClient::at(format!("http://{address}"))
        .state()
        .unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Unreachable);
    assert!(error.message().contains("is unreachable"), "{error}");
    assert!(!error.message().contains("asleep"), "{error}");
}

#[test]
fn a_browser_or_a_foreign_host_is_refused_before_anything_runs() {
    let harness = Harness::new();
    let power = r#"{"schema":"barge.power-request/1","action":"sleep","delay_s":15}"#;
    let send = |headers: &str| {
        harness.raw(&format!(
            "POST /v1/power HTTP/1.1\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{power}",
            power.len()
        ))
    };
    for headers in [
        "Host: localhost\r\nOrigin: http://localhost\r\n",
        "Host: 127.0.0.1\r\nOrigin: null\r\n",
        "Host: evil.example:9777\r\n",
        "Host: 0.0.0.0\r\nOrigin: http://evil.example\r\n",
        "Host: localhost\r\nHost: evil.example\r\n",
        "",
    ] {
        let (status, body) = send(headers);
        assert_eq!(status, 403, "{headers:?} {body}");
        assert!(body.contains(DAEMON_ERROR_SCHEMA), "{body}");
    }
    assert_eq!(harness.state().pending, None);
    // Reads are refused too, which is what DNS rebinding would be after.
    let (status, _) =
        harness.raw("GET /v1/state HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n");
    assert_eq!(status, 403);
    assert_eq!(send("Host: [::1]:9777\r\n").0, 202);
}

#[test]
fn a_tailnet_only_daemon_answers_to_its_magicdns_name_and_listed_hosts() {
    let tailnet = FakeTailnet::default();
    tailnet.up(pc_node());
    let temp = barge::testing::TempDir::new("barged-names").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","allowed_nodes":["macbook.tailnet.ts.net"],"hosts":["pc.example.internal","203.0.113.9"],"state_dir":{}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let harness = Harness::start(
        temp,
        config,
        Some(PeerNode::new("n1", "macbook.tailnet.ts.net")),
        false,
        Some(tailnet),
        Arc::default(),
    );
    let status = |host: &str| {
        harness
            .raw(&format!(
                "GET /v1/state HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            ))
            .0
    };
    for host in [
        "pc.tail1234.ts.net:9777",
        "PC.Tail1234.ts.net.",
        "pc.example.internal",
        "203.0.113.9:9777",
    ] {
        assert_eq!(status(host), 200, "{host}");
    }
    assert_eq!(status("pc.tail9999.ts.net"), 403);
}

#[test]
fn the_control_socket_serves_only_pairing_decisions() {
    let temp = barge::testing::TempDir::new("barged-control").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let mut harness = Harness::lan(temp, config, false);
    let local = harness.local();
    let socket = harness.daemon.control_socket().to_path_buf();
    let raw = |request: &str| {
        let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    };
    let state = raw("GET /v1/state HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(state.starts_with("HTTP/1.1 404 "), "{state}");
    let browser =
        raw("GET /v1/pair/pending HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\n\r\n");
    assert!(browser.starts_with("HTTP/1.1 403 "), "{browser}");
    for host in ["Host: evil.example\r\n", ""] {
        let foreign = raw(&format!(
            "POST /v1/pair/x/approve HTTP/1.1\r\n{host}Content-Length: 0\r\n\r\n"
        ));
        assert!(foreign.starts_with("HTTP/1.1 403 "), "{host:?} {foreign}");
    }
    assert!(local.approve_pair("unknown").is_err());

    // The socket goes when the daemon does.
    harness.running.store(false, Ordering::SeqCst);
    harness.server.take().unwrap().join().unwrap();
    assert!(!socket.exists());
}

/// `barge machine approve` on the daemon's own machine, before it is paired.
#[test]
fn an_unpaired_local_client_finds_the_configured_socket_and_approves() {
    let temp = barge::testing::TempDir::new("barged-local").unwrap();
    let alias = temp.short_alias().unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{},"control":{{"socket":{}}}}}"#,
            serde_json::to_string(temp.path()).unwrap(),
            serde_json::to_string(&alias.child("elsewhere.sock")).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let harness = Harness::start(temp, config, None, false, None, Arc::default());
    let configured = harness.local();
    let keys = KeyPair::generate().unwrap();
    let started = harness
        .client
        .start_pair("MacBook", &keys.public_key_hex())
        .unwrap();

    let machine = Machine::discovered("mid", "pc", "127.0.0.1", harness.address.port()).unwrap();
    let local = DaemonClient::for_local_approval(&machine);
    let pending = local.pending_pairs().unwrap();
    assert_eq!(pending.requests[0].request_id, started.request_id);
    local.approve_pair(&started.request_id).unwrap();
    assert!(configured.pending_pairs().unwrap().requests.is_empty());
}

fn lan_harness() -> Harness {
    let temp = barge::testing::TempDir::new("barged-notify-action").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    Harness::lan(temp, config, false)
}

fn start_pair_notice(harness: &Harness, name: &str) -> (String, ActionCallback) {
    let keys = KeyPair::generate().unwrap();
    let started = harness
        .client
        .start_pair(name, &keys.public_key_hex())
        .unwrap();
    let notices = harness.notifier.notices.lock().unwrap();
    let (notice, callback) = notices
        .iter()
        .find(|(notice, _)| notice.request_id == started.request_id)
        .unwrap();
    assert_eq!(notice.client_name, name);
    (started.request_id, callback.clone())
}

#[test]
fn notification_actions_report_success_for_both_buttons() {
    for (action, outcome, status) in [
        (
            PairAction::Approve,
            PairOutcome::Approved,
            PairStatus::Approved,
        ),
        (PairAction::Deny, PairOutcome::Denied, PairStatus::Denied),
    ] {
        let harness = lan_harness();
        let (request_id, callback) = start_pair_notice(&harness, "MacBook");
        assert_eq!(callback(&request_id, action), outcome, "{action:?}");
        assert_eq!(
            harness.client.pair_status(&request_id).unwrap().status,
            status,
            "{action:?}"
        );
    }
}

#[test]
fn failed_notification_actions_report_failure_and_never_decide() {
    // A failed approve save returns the request to pending, where a terminal
    // can still decide it.
    let harness = lan_harness();
    let (request_id, callback) = start_pair_notice(&harness, "MacBook");
    let blocked = harness._temp.path().join("clients.json");
    std::fs::create_dir(&blocked).unwrap();
    assert_eq!(
        callback(&request_id, PairAction::Approve),
        PairOutcome::Failed
    );
    assert_eq!(
        harness.client.pair_status(&request_id).unwrap().status,
        PairStatus::Pending
    );
    assert!(harness
        .local()
        .pending_pairs()
        .unwrap()
        .requests
        .iter()
        .any(|request| request.request_id == request_id));
    std::fs::remove_dir(&blocked).unwrap();
    harness.local().approve_pair(&request_id).unwrap();
    assert_eq!(
        harness.client.pair_status(&request_id).unwrap().status,
        PairStatus::Approved
    );

    // A deny that no longer applies reports failure too, never denied.
    let harness = lan_harness();
    let (request_id, callback) = start_pair_notice(&harness, "MacBook");
    harness.clock.advance(PAIR_TTL_MS);
    assert_eq!(callback(&request_id, PairAction::Deny), PairOutcome::Failed);
    assert_eq!(
        harness.client.pair_status(&request_id).unwrap().status,
        PairStatus::Expired
    );
}

#[test]
fn superseded_notification_actions_are_ignored_for_both_buttons() {
    for action in [PairAction::Approve, PairAction::Deny] {
        let harness = lan_harness();
        let (first, callback) = start_pair_notice(&harness, "First");
        let (second, _later) = start_pair_notice(&harness, "Second");
        assert_eq!(
            callback(&first, action),
            PairOutcome::Superseded,
            "{action:?}"
        );
        for request_id in [&first, &second] {
            assert_eq!(
                harness.client.pair_status(request_id).unwrap().status,
                PairStatus::Pending,
                "{action:?} {request_id}"
            );
        }
        // Only the stale notification's action was ignored; the request is
        // still decidable from another place.
        harness.local().approve_pair(&first).unwrap();
        assert_eq!(
            harness.client.pair_status(&first).unwrap().status,
            PairStatus::Approved,
            "{action:?}"
        );
    }
}

#[test]
fn lan_pairing_approve_deny_expiry_per_client_auth_and_revoke() {
    let temp = barge::testing::TempDir::new("barged-pair").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","name":"Linux PC","state_dir":{}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let mut harness = Harness::lan(temp, config, false);
    with_loopback_completion(harness.address, || check_lan_pairing(&mut harness));
}

fn check_lan_pairing(harness: &mut Harness) {
    // Match the real time the client signs throughout the exchange.
    harness.clock.follow_system_time();

    // mDNS seam advertised `_barged._tcp` with id, name, mode and protocol version.
    // Wait briefly until serve starts if needed by checking state first (which proves serve loop is running).
    let unauth = harness.client.state().unwrap_err();
    assert_eq!(unauth.kind(), barge_machine::ErrorKind::Refused);
    {
        let ads = harness.mdns.advertised.lock().unwrap();
        assert_eq!(ads.len(), 1);
        assert_eq!(ads[0].service_type, "_barged._tcp");
        assert_eq!(ads[0].instance_name, "Linux PC");
        assert_eq!(ads[0].port, harness.address.port());
        assert_eq!(
            ads[0].txt,
            vec![
                ("id".to_string(), harness.machine_id.clone()),
                ("name".to_string(), "Linux PC".to_string()),
                ("mode".to_string(), "lan".to_string()),
                ("version".to_string(), "1".to_string()),
            ]
        );
    }

    // 1. Pair first client ("MacBook") and approve on the daemon's machine.
    let keys1 = KeyPair::generate().unwrap();
    let started1 = harness
        .client
        .start_pair("MacBook", &keys1.public_key_hex())
        .unwrap();
    let derived1 = keys1
        .derive(
            &parse_public_key(&started1.public_key).unwrap(),
            PairRole::Client,
        )
        .unwrap();
    assert_eq!(
        harness
            .client
            .pair_status(&started1.request_id)
            .unwrap()
            .status,
        PairStatus::Pending
    );

    // Notification seam received the code and request_id.
    {
        let notices = harness.notifier.notices.lock().unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0.request_id, started1.request_id);
        assert_eq!(notices[0].0.client_name, "MacBook");
        assert_eq!(notices[0].0.code, derived1.code());
    }

    // A loopback connection proves nothing: unsigned, it can neither read the
    // pending codes nor decide.
    for unsigned in [
        harness.client.pending_pairs().map(drop),
        harness.client.approve_pair(&started1.request_id).map(drop),
        harness.client.deny_pair(&started1.request_id).map(drop),
    ] {
        let error = unsigned.unwrap_err();
        assert!(error.to_string().contains("HTTP 401"), "{error}");
    }
    let local = harness.local();
    let pending = local.pending_pairs().unwrap();
    assert_eq!(pending.requests.len(), 1);
    assert_eq!(pending.requests[0].code, derived1.code());
    let approved1 = local.approve_pair(&started1.request_id).unwrap();
    assert_eq!(approved1.client.name, "MacBook");
    // Approving elsewhere closes the desktop notification for this request.
    assert_eq!(
        harness.notifier.settled.lock().unwrap().as_slice(),
        [(started1.request_id.clone(), PairOutcome::Approved)]
    );

    let status1 = harness.client.pair_status(&started1.request_id).unwrap();
    assert_eq!(status1.status, PairStatus::Approved);
    let cid1 = status1.client_id.unwrap();
    assert_eq!(cid1, approved1.client.id);

    let client1 = DaemonClient::at(format!("http://{}", harness.address))
        .with_client_key(&cid1, derived1.key().to_vec());
    let state = client1.state().unwrap();
    assert!(state.is_authenticated());
    assert_eq!(state.machine_id, harness.machine_id);
    assert_eq!(state.lan_endpoint, Some(harness.address));
    assert_eq!(state.mac.as_deref(), Some("aa:bb:cc:dd:ee:ff"));
    assert_eq!(state.broadcast, Some(Ipv4Addr::new(192, 0, 2, 255)));

    // 2. Pair second client ("Steam Deck") and approve via signed paired client (client1)!
    let keys2 = KeyPair::generate().unwrap();
    let started2 = harness
        .client
        .start_pair("Steam Deck", &keys2.public_key_hex())
        .unwrap();
    let derived2 = keys2
        .derive(
            &parse_public_key(&started2.public_key).unwrap(),
            PairRole::Client,
        )
        .unwrap();
    assert_eq!(client1.pending_pairs().unwrap().requests.len(), 1);
    let approved2 = client1.approve_pair(&started2.request_id).unwrap();
    assert!(harness
        .notifier
        .settled
        .lock()
        .unwrap()
        .contains(&(started2.request_id.clone(), PairOutcome::Approved)));
    let cid2 = approved2.client.id;
    let client2 = DaemonClient::at(format!("http://{}", harness.address))
        .with_client_key(&cid2, derived2.key().to_vec());
    assert_eq!(client2.state().unwrap().power, PowerState::Awake);
    assert!(harness
        .client
        .presence_hold(Duration::from_secs(30), "unauthorized")
        .is_err());
    assert!(harness.client.presence_allow(60).is_err());
    assert!(harness.client.presence_auto().is_err());
    local.presence_allow(60).unwrap();
    local.presence_auto().unwrap();
    client1.presence_allow(60).unwrap();
    assert!(
        client2
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_override
    );
    client1.presence_auto().unwrap();
    assert!(
        !client2
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_override
    );
    client1
        .presence_hold(Duration::from_secs(30), "first")
        .unwrap();
    client2
        .presence_hold(Duration::from_secs(60), "streaming")
        .unwrap();
    assert_eq!(
        client1
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_hold
            .unwrap()
            .client,
        "Steam Deck"
    );
    client2.presence_release().unwrap();
    assert_eq!(
        client1
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_hold
            .unwrap()
            .client,
        "MacBook"
    );
    client1.presence_release().unwrap();

    // 3. Pair third client and deny via notification action callback.
    let keys3 = KeyPair::generate().unwrap();
    let started3 = harness
        .client
        .start_pair("Intruder", &keys3.public_key_hex())
        .unwrap();
    {
        let notices = harness.notifier.notices.lock().unwrap();
        let (notice, cb) = notices.last().unwrap();
        assert_eq!(notice.request_id, started3.request_id);
        assert_eq!(
            cb(&notice.request_id, PairAction::Deny),
            PairOutcome::Denied
        );
    }
    assert_eq!(
        harness
            .client
            .pair_status(&started3.request_id)
            .unwrap()
            .status,
        PairStatus::Denied
    );
    assert!(local.approve_pair(&started3.request_id).is_err());

    // Denying over the control socket closes its notification too.
    let keys_denied = KeyPair::generate().unwrap();
    let started_denied = harness
        .client
        .start_pair("Rejected", &keys_denied.public_key_hex())
        .unwrap();
    local.deny_pair(&started_denied.request_id).unwrap();
    assert!(harness
        .notifier
        .settled
        .lock()
        .unwrap()
        .contains(&(started_denied.request_id.clone(), PairOutcome::Denied)));
    assert_eq!(
        harness
            .client
            .pair_status(&started_denied.request_id)
            .unwrap()
            .status,
        PairStatus::Denied
    );

    // 4. Pair fourth client and let it expire at the end of the ten-minute
    // lifetime.
    harness.clock.at(harness.clock.now());
    let keys4 = KeyPair::generate().unwrap();
    let started4 = harness
        .client
        .start_pair("Slow Device", &keys4.public_key_hex())
        .unwrap();
    assert_eq!(PAIR_TTL_MS, 600_000);
    assert_eq!(
        harness
            .notifier
            .notices
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .0
            .expires_in,
        Duration::from_millis(PAIR_TTL_MS),
        "the notification is kept for the request's lifetime"
    );
    harness.clock.advance(PAIR_TTL_MS - 1);
    assert_eq!(
        harness
            .client
            .pair_status(&started4.request_id)
            .unwrap()
            .status,
        PairStatus::Pending
    );
    harness.clock.advance(1);
    assert_eq!(
        harness
            .client
            .pair_status(&started4.request_id)
            .unwrap()
            .status,
        PairStatus::Expired
    );
    assert!(local.approve_pair(&started4.request_id).is_err());
    harness.clock.follow_system_time();

    // 5. List clients and revoke client1; client2 still works, client1 is rejected.
    let list = client1.clients().unwrap();
    assert_eq!(list.clients.len(), 2);
    let revoked = client2.revoke_client(&cid1).unwrap();
    assert_eq!(revoked.client_id, cid1);
    assert!(client1.state().is_err());
    assert_eq!(client2.state().unwrap().power, PowerState::Awake);
    assert_eq!(client2.clients().unwrap().clients.len(), 1);

    // Dropping the server withdraws the mDNS advertisement.
    harness.running.store(false, Ordering::SeqCst);
    harness.server.take().unwrap().join().unwrap();
    assert!(harness.mdns.dropped.load(Ordering::SeqCst));
}

#[test]
fn absent_avahi_logs_once_and_keeps_serving() {
    let temp = barge::testing::TempDir::new("barged-no-avahi").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let harness = Harness::lan(temp, config, true);
    let keys = KeyPair::generate().unwrap();
    let started = harness
        .client
        .start_pair("MacBook", &keys.public_key_hex())
        .unwrap();
    assert_eq!(harness.mdns.advertised.lock().unwrap().len(), 1);
    assert!(!started.request_id.is_empty());
}

#[test]
fn legacy_shared_key_migrates_and_signed_requests_keep_working() {
    let temp = barge::testing::TempDir::new("barged-legacy-lan").unwrap();
    let dir = temp.path().to_path_buf();
    let key_path = dir.join("lan.key");
    let config_path = dir.join("config.json");
    let legacy_hex = "ab".repeat(32);
    auth::write_key(&key_path, &legacy_hex).unwrap();
    std::fs::write(
        &config_path,
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","key_file":{}}}"#,
            serde_json::to_string(&key_path).unwrap()
        ),
    )
    .unwrap();

    let key = auth::decode(&legacy_hex, 32).unwrap();
    let config = Config::load(&config_path).unwrap();
    let clock = Arc::new(barged::SystemClock);
    let controller = PowerController::new(Arc::new(RecordingBackend::default()), clock.clone());
    let daemon =
        Arc::new(Daemon::new(&config, controller, Arc::new(FixedLookup(None)), clock).unwrap());
    let server = daemon.bind().unwrap();
    let address = server.local_addr().unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let flag = running.clone();
    let thread = thread::spawn(move || daemon.serve(server, &flag).unwrap());

    // Legacy client has NO x-barge-client-id header and keeps working seamlessly.
    let legacy_client = DaemonClient::at(format!("http://{address}")).with_key(key.clone());
    assert_eq!(legacy_client.state().unwrap().power, PowerState::Awake);
    let clients = legacy_client.clients().unwrap();
    assert_eq!(clients.clients.len(), 1);
    assert_eq!(clients.clients[0].id, "legacy");
    assert_eq!(clients.clients[0].name, "legacy");

    // Wrong key is rejected.
    assert!(DaemonClient::at(format!("http://{address}"))
        .with_key(vec![0; 32])
        .state()
        .is_err());

    // Nonce replay, timestamp skew, path/method tampering, and unsigned requests are still rejected.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let request = |timestamp: u64, nonce: &str, signed_body: &str, body: &str| {
        let ts = timestamp.to_string();
        let sig = auth::sign(
            &key,
            "POST",
            "/v1/power/cancel",
            &ts,
            nonce,
            signed_body.as_bytes(),
        )
        .unwrap();
        format!("POST /v1/power/cancel HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\nx-barge-timestamp: {ts}\r\nx-barge-nonce: {nonce}\r\nx-barge-signature: {sig}\r\n\r\n{body}", body.len())
    };
    let raw = |request: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response.lines().next().unwrap().to_string()
    };
    let body = r#"{"schema":"barge.power-cancel/1"}"#;
    let nonce = "00112233445566778899aabbccddeeff";
    let valid = request(now, nonce, body, body);
    assert!(raw(&valid).contains(" 200 "));
    assert!(raw(&valid).contains(" 401 "));
    assert!(raw(&request(
        now + 300,
        "33332233445566778899aabbccddeeff",
        body,
        body
    ))
    .contains(" 401 "));
    assert!(raw(&request(now, "bad-nonce", body, body)).contains(" 401 "));
    let signed = request(now, "44442233445566778899aabbccddeeff", body, body);
    assert!(raw(&signed.replacen("/v1/power/cancel", "/v1/power", 1)).contains(" 401 "));
    assert!(raw(&signed.replacen("POST", "GET", 1)).contains(" 401 "));
    assert!(
        raw("GET /v1/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .contains(" 401 ")
    );

    // Local `barged clients list` and `barged clients remove` work and immediately
    // revoke access on the live daemon.
    let list_out = Command::new(env!("CARGO_BIN_EXE_barged"))
        .args(["clients", "list", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(list_out.status.success());
    assert!(String::from_utf8_lossy(&list_out.stdout).contains("legacy"));

    let remove_out = Command::new(env!("CARGO_BIN_EXE_barged"))
        .args(["clients", "remove", "legacy", "--config"])
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(remove_out.status.success());
    assert!(legacy_client.state().is_err());

    running.store(false, Ordering::SeqCst);
    thread.join().unwrap();
}

#[test]
fn oversized_body_is_rejected() {
    let harness = Harness::new();
    let request =
        "POST /v1/power HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16385\r\nConnection: close\r\n\r\n";
    let (status, _) = harness.raw(request);
    assert_eq!(status, 413);
}

#[test]
fn stalled_body_times_out_and_the_next_client_is_served() {
    let harness = Harness::new();
    // A completed request confirms the serving thread is running before the
    // stalled connection and its successor are queued in that order.
    assert_eq!(harness.state().power, PowerState::Awake);
    let mut slow = TcpStream::connect(harness.address).unwrap();
    slow.write_all(b"POST /v1/power HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n{")
        .unwrap();
    let start = std::time::Instant::now();
    assert_eq!(harness.state().power, PowerState::Awake);
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    let mut response = String::new();
    slow.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
}

#[test]
fn the_tailnet_listener_refuses_pairing_and_serves_a_paired_client_with_no_allowlist_entry() {
    let tailnet = FakeTailnet::default();
    tailnet.up(pc_node());
    let harness = Harness::combined(
        Some(PeerNode::new("n9", "laptop.tailnet.ts.net")),
        &[],
        tailnet,
    );
    let tailnet_address = harness.wait_for_tailnet();
    // Signed requests carry the real time, so the fake clock follows it.
    harness.clock.follow_system_time();

    // Pairing is a LAN act: the tailnet listener refuses it outright.
    let (status, body) = raw_at(
        tailnet_address,
        "POST /v1/pair HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 400);
    assert!(body.contains("served only on the LAN address"), "{body}");

    // Pair a client on the LAN, as usual.
    let keys = KeyPair::generate().unwrap();
    let started = harness
        .client
        .start_pair("MacBook", &keys.public_key_hex())
        .unwrap();
    let derived = keys
        .derive(
            &parse_public_key(&started.public_key).unwrap(),
            PairRole::Client,
        )
        .unwrap();
    let approved = harness.local().approve_pair(&started.request_id).unwrap();

    // Its signed requests work on the tailnet, though the tailnet allowlist is
    // empty: the paired client is the credential. The state names the node.
    let on_tailnet = DaemonClient::at(format!("http://{tailnet_address}"))
        .with_client_key(&approved.client.id, derived.key().to_vec());
    let state = on_tailnet.state().unwrap();
    assert_eq!(state.machine_id, harness.machine_id);
    assert_eq!(state.tailscale_name.as_deref(), Some("pc.tail1234.ts.net"));
    assert_eq!(state.tailscale_ip, Some(Ipv4Addr::new(100, 64, 0, 7)));

    // The same credentials work on the LAN, and a LAN-only state read stays
    // unsigned-refused.
    let on_lan = DaemonClient::at(format!("http://{}", harness.address))
        .with_client_key(&approved.client.id, derived.key().to_vec());
    assert_eq!(on_lan.state().unwrap().machine_id, harness.machine_id);
    assert_eq!(
        harness.client.state().unwrap_err().kind(),
        barge_machine::ErrorKind::Refused
    );

    // Clients are managed on the LAN only, even by an authenticated client.
    let error = on_tailnet.clients().unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(
        error.message().contains("served only on the LAN address"),
        "{error}"
    );

    // An unpaired caller that is not on the allowlist is refused as before.
    let error = DaemonClient::at(format!("http://{tailnet_address}"))
        .state()
        .unwrap_err();
    assert_eq!(error.kind(), barge_machine::ErrorKind::Refused);
    assert!(
        error.message().contains("is not on the allowlist"),
        "{error}"
    );
}

#[test]
fn an_allowlisted_tailnet_node_is_served_unsigned_and_the_allowlist_still_decides() {
    let tailnet = FakeTailnet::default();
    tailnet.up(pc_node());
    let harness = Harness::combined(
        Some(PeerNode::new("n1", "macbook.tailnet.ts.net")),
        &["macbook.tailnet.ts.net"],
        tailnet,
    );
    let tailnet_address = harness.wait_for_tailnet();
    let state = DaemonClient::at(format!("http://{tailnet_address}"))
        .state()
        .unwrap();
    assert_eq!(state.tailscale_name.as_deref(), Some("pc.tail1234.ts.net"));

    // Power is decided the same way: an allowlisted node may ask for it, and
    // may cancel it.
    let tailnet_client = DaemonClient::at(format!("http://{tailnet_address}"));
    let result = tailnet_client.power(PowerActionKind::Sleep, 15).unwrap();
    assert_eq!(result.action, PowerActionKind::Sleep);
    assert!(tailnet_client.cancel().unwrap().cancelled);
}

#[test]
fn lan_keeps_serving_while_tailscale_is_down_and_the_tailnet_listener_comes_up_later() {
    let tailnet = FakeTailnet::default();
    let temp = barge::testing::TempDir::new("barged-late-tailnet").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","mode":"lan","name":"Linux PC","state_dir":{},"tailscale":{{"listen":"auto","allowed_nodes":["macbook.tailnet.ts.net"]}}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let harness = Harness::start(
        temp,
        config,
        Some(PeerNode::new("n1", "macbook.tailnet.ts.net")),
        false,
        Some(tailnet.clone()),
        Arc::default(),
    );

    // tailscaled has no address yet: the tailnet side is not up, and the LAN
    // half answers all the same.
    thread::sleep(Duration::from_millis(30));
    assert_eq!(harness.daemon.tailnet_address(), None);
    assert!(harness.local().pending_pairs().unwrap().requests.is_empty());

    // Tailscale comes up with an IPv4 address; the listener follows.
    tailnet.up(TailnetSelf {
        dns_name: Some("pc.tail1234.ts.net".to_string()),
        ipv4: Some(Ipv4Addr::LOCALHOST),
    });
    let tailnet_address = harness.wait_for_tailnet();
    assert_eq!(tailnet_address.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    let state = DaemonClient::at(format!("http://{tailnet_address}"))
        .state()
        .unwrap();
    assert_eq!(state.tailscale_name.as_deref(), Some("pc.tail1234.ts.net"));
}

#[test]
fn state_reports_load_block_from_probe_and_caches_for_five_seconds() {
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug, serde::Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct PreLoadPending {
        action: PowerActionKind,
        deadline_unix_ms: u64,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PreLoadState {
        schema: String,
        power: PowerState,
        observed_at_unix_ms: u64,
        pending: Option<PreLoadPending>,
        machine_id: String,
        mac: Option<String>,
        broadcast: Option<Ipv4Addr>,
        tailscale_name: Option<String>,
        tailscale_ip: Option<Ipv4Addr>,
    }

    struct FakeUserActiveBackend {
        user_active: Mutex<Option<bool>>,
    }
    impl PowerBackend for FakeUserActiveBackend {
        fn perform(&self, _action: PowerActionKind) -> Result<Box<dyn barged::PowerTransition>> {
            Ok(Box::new(barged::Settled))
        }
        fn inhibit_idle_sleep(&self, _why: &str) -> Result<barged::IdleInhibitor> {
            Err(barged::Error::new("unused"))
        }
        fn user_active(&self) -> Option<bool> {
            *self.user_active.lock().unwrap()
        }
    }

    struct CountingLoadProbe {
        calls: AtomicUsize,
        load: Mutex<Option<barge_machine::MachineLoad>>,
    }
    impl barged::LoadProbe for CountingLoadProbe {
        fn sample(&self, controller: &PowerController) -> Option<barge_machine::MachineLoad> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut load = self.load.lock().unwrap().clone()?;
            let activity = controller.user_activity();
            load.user_active = activity.user_active;
            load.user_active_source = activity.source;
            Some(load)
        }
    }

    let temp = barge::testing::TempDir::new("barged-state-load").unwrap();
    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","allowed_nodes":["mac.ts.net"],"state_dir":{}}}"#,
            serde_json::to_string(temp.path()).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let clock = Arc::new(FakeClock::default());
    clock.at(10_000);
    let backend = Arc::new(FakeUserActiveBackend {
        user_active: Mutex::new(Some(true)),
    });
    let controller = PowerController::new(backend.clone(), clock.clone());
    let probe = Arc::new(CountingLoadProbe {
        calls: AtomicUsize::new(0),
        load: Mutex::new(Some(barge_machine::MachineLoad {
            mem_available_bytes: Some(21 * 1024 * 1024 * 1024),
            mem_total_bytes: Some(30 * 1024 * 1024 * 1024),
            mem_pressure: Some(0.02),
            load_per_core: Some(0.5),
            user_active: None,
            ..Default::default()
        })),
    });
    let daemon = Arc::new(
        Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(Some(PeerNode::new("n1", "mac.ts.net")))),
            clock.clone(),
        )
        .unwrap()
        .with_load_probe(probe.clone()),
    );
    let listener = daemon.bind().unwrap();
    let addr = listener.local_addr().unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let server_daemon = Arc::clone(&daemon);
    let server_running = Arc::clone(&running);
    let handle = thread::spawn(move || server_daemon.serve(listener, &server_running).unwrap());

    let client = DaemonClient::at(format!("http://{addr}"));
    let pending_result = client.power(PowerActionKind::Sleep, 15).unwrap();
    let (status, pre_load_body) = raw_at(
        addr,
        "GET /v1/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    let frozen: PreLoadState = serde_json::from_str(&pre_load_body).unwrap();
    assert_eq!(frozen.schema, STATE_SCHEMA);
    assert_eq!(frozen.power, PowerState::Awake);
    assert_eq!(frozen.observed_at_unix_ms, 10_000);
    assert_eq!(frozen.machine_id, daemon.state_store().machine_id());
    assert_eq!(
        frozen.pending,
        Some(PreLoadPending {
            action: PowerActionKind::Sleep,
            deadline_unix_ms: pending_result.deadline_unix_ms,
        })
    );
    assert!(frozen.mac.is_none());
    assert!(frozen.broadcast.is_none());
    assert!(frozen.tailscale_name.is_none());
    assert!(frozen.tailscale_ip.is_none());
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    let without_load = client.state().unwrap();
    assert!(without_load.load.is_none());
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);

    let first = client.state_with_load().unwrap();
    let load = first.load.expect("state includes load block");
    assert_eq!(load.mem_available_bytes, Some(21 * 1024 * 1024 * 1024));
    assert_eq!(load.mem_total_bytes, Some(30 * 1024 * 1024 * 1024));
    assert_eq!(load.mem_pressure, Some(0.02));
    assert_eq!(load.load_per_core, Some(0.5));
    assert_eq!(load.user_active, Some(true));
    assert_eq!(
        load.user_active_source,
        barge_machine::UserActivitySource::Logind
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

    // Within 5 s, cached value is returned without re-probing.
    *backend.user_active.lock().unwrap() = Some(false);
    clock.advance(4_999);
    let cached = client.state_with_load().unwrap();
    assert_eq!(cached.load.as_ref().and_then(|l| l.user_active), Some(true));
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);

    // At 5 s, cache expires and re-probes.
    clock.advance(1);
    let refreshed = client.state_with_load().unwrap();
    assert_eq!(
        refreshed.load.as_ref().and_then(|l| l.user_active),
        Some(false)
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);

    // When all fields are unreadable, `load` is omitted from JSON.
    *probe.load.lock().unwrap() = None;
    clock.advance(5_000);
    let empty = client.state_with_load().unwrap();
    assert!(empty.load.is_none());

    running.store(false, Ordering::SeqCst);
    handle.join().unwrap();
}

#[test]
fn allow_runs_requires_a_signed_client_on_the_tailnet() {
    let harness = Harness::new();
    let key = [9; 32];
    let paired = harness
        .daemon
        .state_store()
        .add_client("paired", &key, 0)
        .unwrap();
    let post = |body: &str| {
        harness.raw(&format!("POST /v1/presence/allow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()))
    };
    let (status, body) = post("{}");
    assert_eq!(status, 403);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"],
        "paired_client_required"
    );
    assert_eq!(
        signed_allow(harness.address, &paired.id, &key, &harness.clock, "{}").0,
        200
    );
    assert_eq!(post("{}").0, 403);
    assert!(
        harness
            .client
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_override
    );
    harness.client.presence_auto().unwrap();
    assert!(
        !harness
            .client
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_override
    );
    harness
        .client
        .presence_hold(Duration::from_secs(30), "active")
        .unwrap();
    let (status, body) = signed_allow(harness.address, &paired.id, &key, &harness.clock, "{}");
    assert_eq!(status, 409);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["error"],
        "presence_held"
    );
}

#[test]
fn barge_machine_run_resolve_and_preview_use_live_barged_load() {
    use barge::run::{
        Capabilities, Fallback, PlatformConstraint, Resolution, RunOwner, RunPreview, RunRequest,
        RunSource,
    };
    use barge::{Barge, FakeOs, ManualClock};
    use barge_machine::{Machine, Registry};

    struct MutableLoadProbe(Mutex<Option<barge_machine::MachineLoad>>);
    impl barged::LoadProbe for MutableLoadProbe {
        fn sample(&self, _controller: &PowerController) -> Option<barge_machine::MachineLoad> {
            self.0.lock().unwrap().clone()
        }
    }

    let temp = barge::testing::TempDir::new("barged-placement-e2e").unwrap();
    let daemon_dir = temp.folder("daemon").unwrap();
    let account_dir = temp.folder("account").unwrap();
    let checkout_dir = temp.folder("checkout").unwrap();

    let config = Config::parse(
        format!(
            r#"{{"listen":"127.0.0.1:0","allowed_nodes":["mac.ts.net"],"state_dir":{}}}"#,
            serde_json::to_string(&daemon_dir).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let clock = Arc::new(FakeClock::default());
    clock.at(1_000);
    let controller = PowerController::new(Arc::new(RecordingBackend::default()), clock.clone());
    let probe = Arc::new(MutableLoadProbe(Mutex::new(Some(
        barge_machine::MachineLoad {
            mem_available_bytes: Some(21 * 1024 * 1024 * 1024),
            mem_total_bytes: Some(30 * 1024 * 1024 * 1024),
            mem_pressure: Some(0.01),
            load_per_core: Some(0.25),
            user_active: Some(true),
            user_active_source: barge_machine::UserActivitySource::Logind,
            ..Default::default()
        },
    ))));
    let daemon = Arc::new(
        Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(Some(PeerNode::new("n1", "mac.ts.net")))),
            clock.clone(),
        )
        .unwrap()
        .with_load_probe(probe.clone()),
    );
    let key = [7; 32];
    let paired = daemon.state_store().add_client("test", &key, 0).unwrap();
    let listener = daemon.bind().unwrap();
    let addr = listener.local_addr().unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let server_daemon = Arc::clone(&daemon);
    let server_running = Arc::clone(&running);
    let handle = thread::spawn(move || server_daemon.serve(listener, &server_running).unwrap());

    // Register `bazzite` in `machines.json` and `run-targets.json`.
    let registry = Registry::open(&account_dir).unwrap();
    let machine = Machine::new_without_mac("bazzite", "127.0.0.1")
        .unwrap()
        .with_daemon_port(addr.port())
        .unwrap();
    registry.add(machine).unwrap();
    std::fs::write(
        account_dir.join("run-targets.json"),
        serde_json::json!({
            "remote": [{
                "machine": "bazzite",
                "platform": "linux-x86_64",
                "max": 2,
                "capabilities": {"cores": 16, "memory_gib": 30}
            }]
        })
        .to_string(),
    )
    .unwrap();

    let barge = Barge::open_with(
        &account_dir,
        Arc::new(FakeOs::new()),
        Arc::new(ManualClock::new(1_000)),
    )
    .unwrap();
    let request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Capabilities::default(),
        image: None,
        version: Default::default(),
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: "https://example.test/project.git".to_owned(),
            base: "base".to_owned(),
            tree: "tree".to_owned(),
            bundle: None,
            archive: None,
            patch: None,
        },
        command: vec!["check".to_owned()],
        cwd: None,
        env: Default::default(),
        env_place_defaults: Default::default(),
        budget: Duration::from_secs(30),
        fallback: Fallback::LocalAllowed,
        container_project: None,
        owner: RunOwner::Checkout(checkout_dir),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        submodules: None,
        secrets: Vec::new(),
    };

    // 1. User active on bazzite -> skipped, falls back to host.
    let preview = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));
    assert!(preview
        .why()
        .contains("bazzite skipped (user active, source: logind)"));
    let resolution = barge_machine::run_resolve(&barge, &request, None, &mut |_| {}).unwrap();
    assert!(matches!(resolution, Resolution::LocalNative { .. }));

    let client = DaemonClient::at(format!("http://{addr}"));
    assert_eq!(
        signed_allow(addr, &paired.id, &key, &clock, r#"{"ttl_s":60}"#).0,
        200
    );
    let preview = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(matches!(preview, RunPreview::Remote { ref machine, .. } if machine == "bazzite"));
    client.presence_auto().unwrap();
    let preview = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));

    // 2. User inactive, but RAM below 7.5 GiB default floor -> skipped, falls back to host.
    *probe.0.lock().unwrap() = Some(barge_machine::MachineLoad {
        mem_available_bytes: Some(5 * 1024 * 1024 * 1024),
        mem_total_bytes: Some(30 * 1024 * 1024 * 1024),
        mem_pressure: Some(0.01),
        load_per_core: Some(0.25),
        user_active: Some(false),
        ..Default::default()
    });
    clock.advance(5_000);
    let preview = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));
    assert!(preview.why().contains("low memory"));

    // 3. Healthy RAM and user inactive -> selects and leases bazzite.
    *probe.0.lock().unwrap() = Some(barge_machine::MachineLoad {
        mem_available_bytes: Some(21 * 1024 * 1024 * 1024),
        mem_total_bytes: Some(30 * 1024 * 1024 * 1024),
        mem_pressure: Some(0.01),
        load_per_core: Some(0.25),
        user_active: Some(false),
        ..Default::default()
    });
    clock.advance(5_000);
    let preview = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "bazzite"
    ));
    assert_eq!(preview.why(), "bazzite: 2 of 2 free, 21 GiB available");

    client
        .presence_hold(Duration::from_secs(30), "streaming")
        .unwrap();
    let held = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(matches!(held, RunPreview::LocalNative { .. }));
    assert!(held
        .why()
        .contains("bazzite skipped (user active, source: idle_monitor)"));
    assert!(matches!(
        barge_machine::run_resolve(&barge, &request, None, &mut |_| {}).unwrap(),
        Resolution::LocalNative { .. }
    ));
    client.presence_release().unwrap();

    let resolution = barge_machine::run_resolve(&barge, &request, None, &mut |_| {}).unwrap();
    let Resolution::Remote { lease, why, .. } = resolution else {
        panic!("expected remote lease, got {resolution:?}");
    };
    assert_eq!(lease.machine(), "bazzite");
    assert_eq!(why, "bazzite: 2 of 2 free, 21 GiB available");
    barge.machine_return(lease.id()).unwrap();

    running.store(false, Ordering::SeqCst);
    handle.join().unwrap();
}

#[test]
fn state_with_load_reads_presence_directory_when_configured() {
    use barged::{write_presence_atomic, PresenceDocument, PresenceState, PRESENCE_SCHEMA};

    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Pre196PowerState {
        Awake,
        Asleep,
        Unknown,
    }

    #[derive(Debug, Default, serde::Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    enum Pre196UserActivitySource {
        IdleMonitor,
        ResumeGrace,
        Logind,
        #[default]
        Unknown,
    }

    #[derive(Debug, serde::Deserialize)]
    struct Pre196Load {
        #[serde(default)]
        user_active: Option<bool>,
        #[serde(default)]
        user_active_source: Pre196UserActivitySource,
    }

    #[derive(Debug, serde::Deserialize)]
    struct Pre196State {
        schema: String,
        power: Pre196PowerState,
        observed_at_unix_ms: u64,
        machine_id: String,
        load: Option<Pre196Load>,
    }

    let temp = barge::testing::TempDir::new("barged-presence-http").unwrap();
    let state_dir = temp.folder("state").unwrap();
    let presence_dir = temp.folder("presence").unwrap();
    let config = Config::parse(
        format!(
            r#"{{
                "listen":"127.0.0.1:0",
                "allowed_nodes":["mac.ts.net"],
                "state_dir":{},
                "presence":{{"dir":{},"max_age_s":600}}
            }}"#,
            serde_json::to_string(&state_dir).unwrap(),
            serde_json::to_string(&presence_dir).unwrap()
        )
        .as_bytes(),
    )
    .unwrap();
    let clock = Arc::new(FakeClock::default());
    clock.at(1_000_000);
    let controller = PowerController::new(Arc::new(RecordingBackend::default()), clock.clone());
    let daemon = Arc::new(
        Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(Some(PeerNode::new("n1", "mac.ts.net")))),
            clock.clone(),
        )
        .unwrap(),
    );
    let key = [7; 32];
    let paired = daemon.state_store().add_client("test", &key, 0).unwrap();
    let listener = daemon.bind().unwrap();
    let addr = listener.local_addr().unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let server_daemon = Arc::clone(&daemon);
    let server_running = Arc::clone(&running);
    let handle = thread::spawn(move || server_daemon.serve(listener, &server_running).unwrap());

    let client = DaemonClient::at(format!("http://{addr}"));

    // 1. Missing presence file -> unknown.
    let missing = client.state_with_load().unwrap();
    let load = missing.load.expect("host load present");
    assert_eq!(load.user_active, None);
    assert_eq!(
        load.user_active_source,
        barge_machine::UserActivitySource::Unknown
    );

    // Fresh presence is reported through the old source enum plus a new field.
    write_presence_atomic(
        &presence_dir.join("tom.json"),
        &PresenceDocument {
            schema: PRESENCE_SCHEMA.to_string(),
            state: PresenceState::Active,
            since_unix_ms: 950_000,
            refreshed_at_unix_ms: 990_000,
            source: "idle_monitor".to_string(),
            idle_suspend_after_s: None,
        },
    )
    .unwrap();
    clock.advance(5_000);
    let active = client.state_with_load().unwrap().load.unwrap();
    assert_eq!(active.user_active, Some(true));
    assert_eq!(
        active.user_active_source,
        barge_machine::UserActivitySource::IdleMonitor
    );
    assert_eq!(active.user_active_via.as_deref(), Some("presence_file"));
    assert_eq!(active.presence_source.as_deref(), Some("idle_monitor"));

    let (status, body) = raw_at(
        addr,
        "GET /v1/state?load=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    let current: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(current["load"]["user_active_source"], "idle_monitor");
    assert_eq!(current["load"]["user_active_via"], "presence_file");
    assert_eq!(current["load"]["presence_source"], "idle_monitor");
    let legacy: Pre196State = serde_json::from_str(&body).unwrap();
    let old_load = legacy.load.unwrap();
    assert_eq!(old_load.user_active, Some(true));
    assert_eq!(
        old_load.user_active_source,
        Pre196UserActivitySource::IdleMonitor
    );
    assert_eq!(legacy.schema, STATE_SCHEMA);
    assert!(matches!(legacy.power, Pre196PowerState::Awake));
    for (wire, expected) in [
        ("\"awake\"", Pre196PowerState::Awake),
        ("\"asleep\"", Pre196PowerState::Asleep),
        ("\"unknown\"", Pre196PowerState::Unknown),
    ] {
        assert_eq!(
            serde_json::from_str::<Pre196PowerState>(wire).unwrap(),
            expected
        );
    }
    assert!(legacy.observed_at_unix_ms > 0);
    assert!(!legacy.machine_id.is_empty());

    // Fresh idle presence uses the same compatible source representation.
    write_presence_atomic(
        &presence_dir.join("tom.json"),
        &PresenceDocument {
            schema: PRESENCE_SCHEMA.to_string(),
            state: PresenceState::Idle,
            since_unix_ms: 1_005_000,
            refreshed_at_unix_ms: 1_005_000,
            source: "idle_monitor".to_string(),
            idle_suspend_after_s: None,
        },
    )
    .unwrap();
    clock.advance(5_000);
    let idle = client.state_with_load().unwrap().load.unwrap();
    assert_eq!(idle.user_active, Some(false));
    assert_eq!(
        idle.user_active_source,
        barge_machine::UserActivitySource::IdleMonitor
    );
    assert_eq!(idle.user_active_via.as_deref(), Some("presence_file"));
    assert_eq!(idle.presence_source.as_deref(), Some("idle_monitor"));
    write_presence_atomic(
        &presence_dir.join("guest.json"),
        &PresenceDocument {
            schema: PRESENCE_SCHEMA.to_string(),
            state: PresenceState::Active,
            since_unix_ms: 1_010_000,
            refreshed_at_unix_ms: 1_010_000,
            source: "inhibitor".to_string(),
            idle_suspend_after_s: None,
        },
    )
    .unwrap();
    clock.advance(5_000);
    let multi = client.state_with_load().unwrap().load.unwrap();
    assert_eq!(multi.user_active, Some(true));
    assert_eq!(
        multi.user_active_source,
        barge_machine::UserActivitySource::IdleMonitor
    );
    assert_eq!(multi.user_active_via.as_deref(), Some("presence_file"));
    assert_eq!(multi.presence_source.as_deref(), Some("inhibitor"));

    let post_allow = |body: &str| signed_allow(addr, &paired.id, &key, &clock, body);
    for invalid in [r#"{"ttl_s":59}"#, r#"{"ttl_s":86401}"#, r#"{"ttl_s":null}"#] {
        assert_eq!(post_allow(invalid).0, 400, "{invalid}");
    }
    let (status, reply) = post_allow("{}");
    assert_eq!(status, 200);
    let default_allow: barge_machine::PresenceResult = serde_json::from_str(&reply).unwrap();
    assert_eq!(default_allow.until_unix_ms, Some(clock.now() + 1_800_000));
    assert!(client.state().unwrap().load.is_none());

    let (status, body) = raw_at(
        addr,
        "GET /v1/state?load=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(status, 200);
    let legacy: Pre196State = serde_json::from_str(&body).unwrap();
    let old_load = legacy.load.unwrap();
    assert_eq!(old_load.user_active, Some(false));
    assert_eq!(
        old_load.user_active_source,
        Pre196UserActivitySource::IdleMonitor
    );
    let state: State = serde_json::from_str(&body).unwrap();
    let allowed = state.load.unwrap();
    assert!(allowed.presence_override);
    assert_eq!(
        allowed.presence_override_expires_at_unix_ms,
        default_allow.until_unix_ms
    );

    let assert_automatic = || {
        let (status, body) = raw_at(
            addr,
            "GET /v1/state?load=1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(status, 200);
        let state: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(state["load"]["user_active"], true);
        assert_eq!(state["load"]["user_active_via"], "presence_file");
        assert_eq!(state["load"]["presence_source"], "inhibitor");
        assert!(state["load"].get("presence_override").is_none());
        assert!(state["load"]
            .get("presence_override_expires_at_unix_ms")
            .is_none());
    };
    assert_eq!(client.presence_auto().unwrap().until_unix_ms, None);
    assert_automatic();

    assert_eq!(
        serde_json::from_str::<barge_machine::PresenceResult>(&post_allow(r#"{"ttl_s":60}"#).1)
            .unwrap()
            .until_unix_ms,
        Some(clock.now() + 60_000)
    );
    clock.advance(59_999);
    assert!(
        client
            .state_with_load()
            .unwrap()
            .load
            .unwrap()
            .presence_override
    );
    clock.advance(1);
    assert_automatic();

    assert_eq!(post_allow(r#"{"ttl_s":86400}"#).0, 200);
    client
        .presence_hold(Duration::from_secs(30), "streaming")
        .unwrap();
    let held = client.state_with_load().unwrap().load.unwrap();
    assert_eq!(held.user_active, Some(true));
    assert!(held.presence_hold.is_some());
    assert!(!held.presence_override);
    assert_eq!(held.presence_override_expires_at_unix_ms, None);
    assert_eq!(held.presence_source, None);
    assert_eq!(post_allow("{}").0, 409);
    client.presence_release().unwrap();
    assert_automatic();

    client
        .presence_hold(Duration::from_secs(30), "streaming")
        .unwrap();
    client.presence_auto().unwrap();
    assert!(client
        .state_with_load()
        .unwrap()
        .load
        .unwrap()
        .presence_hold
        .is_some());
    client.presence_release().unwrap();
    assert_automatic();

    // 5. After max_age_s (600s) passes without heartbeats -> stale -> unknown.
    clock.advance(605_000);
    let stale = client.state_with_load().unwrap().load.unwrap();
    assert_eq!(stale.user_active, None);
    assert_eq!(
        stale.user_active_source,
        barge_machine::UserActivitySource::Unknown
    );
    assert_eq!(stale.user_active_via, None);
    assert_eq!(stale.presence_source, None);

    running.store(false, Ordering::SeqCst);
    handle.join().unwrap();
}

#[test]
fn presence_client_round_trip() {
    let harness = Harness::with_identity(&["mac"], Some(PeerNode::new("id", "mac")));
    let result = harness
        .client
        .presence_hold(Duration::from_secs(180), "streaming")
        .unwrap();
    assert_eq!(result.until_unix_ms, Some(1_180_000));
    let load = harness.client.state_with_load().unwrap().load.unwrap();
    assert_eq!(load.user_active, Some(true));
    assert_eq!(load.user_active_via.as_deref(), Some("hold"));
    assert_eq!(load.presence_hold.unwrap().client, "mac");
    assert_eq!(
        harness.client.presence_release().unwrap().until_unix_ms,
        None
    );
    assert!(harness
        .client
        .state_with_load()
        .unwrap()
        .load
        .and_then(|l| l.presence_hold)
        .is_none());
}
