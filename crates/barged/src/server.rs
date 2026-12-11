//! The HTTP surface: power endpoints, pairing, approval and client revocation.
//!
//! Every response is JSON with a `schema` field, errors included. The daemon
//! handles one request at a time on purpose: there is one operator and one
//! pending power action, so a thread pool would add concurrency (and races)
//! without adding anything.

mod control;
mod guard;
mod services;

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use barge::run::UserActivitySource;
use barge_machine::{
    auth, base64, source_upload, Cancel, CancelResult, ClientList, ClientRevoked, DaemonError,
    MachineLoad, PairApproved, PairCommit, PairDecision, PairDenied, PairRequest, PairReveal,
    PairStatus, PowerRequest, PowerResult, PowerState, PresenceHold, PresenceResult,
    RunCancelRequest, RunGitCredentialRequest, RunHaveRequest, RunOutputStream, RunStartRequest,
    RunStreamEvent, RunStreamEventKind, RunUploadRequest, State, CANCEL_SCHEMA,
    DEFAULT_PRESENCE_ALLOW_TTL_S, PAIR_COMMIT_SCHEMA, PAIR_DECISION_SCHEMA, PAIR_REQUEST_SCHEMA,
    PAIR_REVEAL_SCHEMA, POWER_REQUEST_SCHEMA, PRESENCE_ALLOW_TTL_S, PRESENCE_RESULT_SCHEMA,
    RUN_CANCEL_REQUEST_SCHEMA, RUN_GIT_CREDENTIAL_REQUEST_SCHEMA, RUN_HAVE_REQUEST_SCHEMA,
    RUN_KEEPALIVE_HEADER, RUN_OUTPUT_SHA256_HEADER, RUN_START_REQUEST_SCHEMA,
    RUN_UPLOAD_REQUEST_SCHEMA,
};

use sha2::{Digest, Sha256};

use self::control::ControlSocket;
use crate::config::{ControlSettings, PresenceConfig, Serving, TailnetListen};
use crate::idle_suspend::{Handback, HandbackSettings, Work};
use crate::mdns::{MdnsAdvertiser, MdnsRegistration, ServiceAdvertisement};
use crate::net::{NetworkLookup, SystemNetworkLookup};
use crate::notify::{PairAction, PairNotification, PairingNotifier};
use crate::pairing::{PairDecisionError, PairStartError, PairingStore};
use crate::runs::registry::StreamAttach;
use crate::runs::{LogChunk, RetainedOutput, RunError, RunManager};
use crate::state::{DaemonState, LEGACY_CLIENT_ID};
use crate::tailnet::{TailnetSelf, TailnetSide, TailnetStatus, TailscaleStatus, Timing};
use crate::{
    Allowlist, Clock, Config, Error, PeerLookup, PeerNode, PowerController, RequestError,
    SystemClock,
};

/// The largest request body the daemon reads for control endpoints.
const MAX_BODY: u64 = 16 * 1024;
/// The largest request body accepted on `POST /v1/runs/start` and
/// `POST /v1/runs/<id>/git-credential` (leaving headroom for sealed secrets).
const MAX_RUN_CONTROL_BODY: u64 = 256 * 1024;
/// The largest request body accepted on `POST /v1/runs/upload` (64 MiB).
const MAX_UPLOAD_BODY: u64 = 64 * 1024 * 1024;
/// Maximum concurrent off-loop `/v1/runs/upload` and `/v1/runs/have` handlers.
const MAX_CONCURRENT_OFFLOOP: usize = 4;
/// Chunk size for replaying a retained on-disk log over `/v1/runs/<id>/stream`.
const REPLAY_CHUNK_BYTES: usize = 4096;
/// How long a blocked accept waits before the stop flag is checked again.
const ACCEPT_POLL: Duration = Duration::from_millis(100);
const READ_TIMEOUT: Duration = Duration::from_secs(3);
const UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const SOURCE_UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(600);
const STREAM_KEEPALIVE: Duration = Duration::from_secs(15);
const STREAM_POLL: Duration = Duration::from_millis(100);
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADERS: usize = 16 * 1024;
/// How long a sampled `load` block is cached on `GET /v1/state` (5 seconds).
const LOAD_CACHE_TTL_MS: u64 = 5_000;
/// Maximum time `serve_all` waits for cancelled runs to stop, and for their
/// containers and units to be verified gone, when the daemon shuts down. A run
/// may take up to the 30-second reap timeout, so this leaves room for that.
const RUN_SHUTDOWN_WAIT: Duration = Duration::from_secs(40);

/// Seam for sampling live memory, load and user-activity metrics when a caller
/// opts in to them on `GET /v1/state?load=1`.
pub trait LoadProbe: Send + Sync + 'static {
    /// Sample current machine load, returning `None` when unavailable.
    fn sample(&self, controller: &PowerController) -> Option<MachineLoad>;
}

/// Default probe: reads OS memory, PSI pressure and loadavg, plus user
/// activity from configured presence files or the power controller's backend.
#[derive(Clone)]
pub struct SystemLoadProbe {
    presence: Option<PresenceConfig>,
    clock: Arc<dyn Clock>,
}

impl Default for SystemLoadProbe {
    fn default() -> Self {
        Self {
            presence: None,
            clock: Arc::new(SystemClock),
        }
    }
}

impl fmt::Debug for SystemLoadProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemLoadProbe")
            .field("presence", &self.presence)
            .finish_non_exhaustive()
    }
}

impl SystemLoadProbe {
    /// Construct a probe that reads `user_active` from `presence` when set,
    /// falling back to `controller.user_activity()` when `None`.
    pub fn with_presence(presence: Option<PresenceConfig>, clock: Arc<dyn Clock>) -> Self {
        Self { presence, clock }
    }
}

impl LoadProbe for SystemLoadProbe {
    fn sample(&self, controller: &PowerController) -> Option<MachineLoad> {
        let host = barge::os::host_load();
        let (activity, presence_source) = match &self.presence {
            Some(presence) => {
                let reading = crate::presence::read_presence_activity(
                    &presence.dir,
                    self.clock.now_unix_ms(),
                    presence.max_age_s,
                );
                (reading.activity, reading.source)
            }
            None => (controller.user_activity(), None),
        };
        let via_presence = activity.source == UserActivitySource::PresenceFile;
        let load = MachineLoad {
            mem_available_bytes: host.mem_available_bytes,
            mem_total_bytes: host.mem_total_bytes,
            mem_pressure: host.mem_pressure,
            load_per_core: host.load_per_core,
            user_active: activity.user_active,
            user_active_source: match activity.source {
                UserActivitySource::PresenceFile => UserActivitySource::IdleMonitor,
                source => source,
            },
            user_active_via: via_presence.then(|| "presence_file".to_string()),
            presence_source: via_presence.then_some(presence_source).flatten(),
            ..MachineLoad::default()
        };
        (!load.is_empty()).then_some(load)
    }
}

struct CachedLoad {
    observed_at_unix_ms: u64,
    load: Option<MachineLoad>,
}

#[derive(Default)]
struct PresenceControls {
    holds: HashMap<String, PresenceHold>,
    allow_until_unix_ms: Option<u64>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyPresenceRequest {}

/// Which listener a request came in on. Pairing and client management are a
/// LAN act, so they are served only on the LAN surface; the tailnet surface
/// authenticates by a paired client's signature or by the allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Lan,
    Tailnet,
}

/// One daemon: state, power, mDNS advertisement, pairing and client auth.
pub struct Daemon {
    listen: SocketAddr,
    display_name: String,
    /// Extra names a `Host` header may use for this machine.
    hosts: Vec<String>,
    /// The local control socket a LAN daemon serves while it runs.
    control: ControlSettings,
    controller: PowerController,
    peers: Arc<dyn PeerLookup>,
    allowlist: Allowlist,
    clock: Arc<dyn Clock>,
    state: Arc<DaemonState>,
    pairing: Arc<PairingStore>,
    refuse_legacy_pairing: bool,
    network: Arc<dyn NetworkLookup>,
    notifier: Arc<dyn PairingNotifier>,
    advertiser: Arc<dyn MdnsAdvertiser>,
    serving: Serving,
    /// The tailnet listener's address, when the config names one for the
    /// combined shape; the side is built from it.
    tailnet_listen: Option<TailnetListen>,
    tailnet: Option<Mutex<TailnetSide>>,
    /// Asks tailscaled for this node's name in the tailnet-only shape, which
    /// has no tailnet side to learn it from.
    node_status: Option<Box<dyn TailnetStatus>>,
    nonces: Arc<Mutex<HashMap<String, u64>>>,
    runs: Arc<RunManager>,
    offloop_in_flight: Arc<AtomicUsize>,
    load_probe: Arc<dyn LoadProbe>,
    load_cache: Mutex<Option<CachedLoad>>,
    presence: Arc<Mutex<PresenceControls>>,
    /// Desktop presence files the idle hand-back reads. The load sample keeps
    /// its own copy through its probe.
    presence_config: Option<PresenceConfig>,
    /// `power.idle_suspend_after_s` as the operator wrote it; absent follows
    /// the desktop's own policy.
    idle_suspend_after_s: Option<u64>,
    /// The running idle hand-back, when this build started one.
    idle_suspend: Mutex<Option<Handback>>,
    /// Serializes run admission with the hand-back's sleep request. A run is
    /// admitted only while no countdown is pending, and the hand-back reads
    /// the active work under the same lock before it schedules one.
    admission: Arc<Mutex<()>>,
}

/// RAII counter guard for concurrent off-loop upload/have handlers.
struct OffloopGuard(Arc<AtomicUsize>);

impl OffloopGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        let mut current = counter.load(Ordering::SeqCst);
        loop {
            if current >= MAX_CONCURRENT_OFFLOOP {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(Self(Arc::clone(counter))),
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for OffloopGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Shared caller-authorization state cloned into worker threads for
/// off-accept-loop endpoints (`/v1/runs/upload` and `/v1/runs/have`).
#[derive(Clone)]
struct AuthContext {
    peers: Arc<dyn PeerLookup>,
    allowlist: Allowlist,
    clock: Arc<dyn Clock>,
    state: Arc<DaemonState>,
    serving: Serving,
    nonces: Arc<Mutex<HashMap<String, u64>>>,
}

/// Validated LAN auth headers and paired client key shared between pre-body
/// screening (`precheck_caller`) and full body HMAC verification (`authorize_lan`).
struct ValidatedLanHeaders<'a> {
    client: crate::state::ClientRecord,
    key: Vec<u8>,
    timestamp: &'a str,
    seconds: u64,
    now: u64,
    nonce: &'a str,
    signature: &'a str,
}

#[derive(Debug)]
struct AuthorizedCaller {
    node: PeerNode,
    response_mac: Option<auth::ResponseMac>,
}

impl AuthorizedCaller {
    fn authenticate_response(self, response_mac: &mut Option<auth::ResponseMac>) -> PeerNode {
        *response_mac = self.response_mac;
        self.node
    }
}

impl AuthContext {
    fn has_lan(&self) -> bool {
        matches!(self.serving, Serving::Lan | Serving::Both)
    }

    /// Lightweight caller gate run BEFORE reading a large request body:
    /// - On the tailnet (without LAN auth headers), verifies the peer against
    ///   Tailscale `whois` and the allowlist immediately.
    /// - On the LAN (or tailnet with LAN auth headers), requires the headers
    ///   to name an existing paired client with a valid timestamp window,
    ///   16-byte hex nonce, and 32-byte hex signature format.
    ///
    /// Full HMAC verification still runs over the complete body afterwards.
    fn precheck_caller(
        &self,
        headers: &[(String, String)],
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<(), Refusal> {
        match surface {
            Surface::Lan => self.precheck_lan_headers(headers),
            Surface::Tailnet if self.has_lan() => {
                if headers_have_auth(headers) {
                    self.precheck_lan_headers(headers)
                        .or_else(|_| self.authorize(peer).map(|_| ()))
                } else {
                    self.authorize(peer).map(|_| ())
                }
            }
            Surface::Tailnet => self.authorize(peer).map(|_| ()),
        }
    }

    fn validate_lan_headers<'a>(
        &self,
        headers: &'a [(String, String)],
    ) -> std::result::Result<ValidatedLanHeaders<'a>, Refusal> {
        let refused = || (401, failure("not_authorized", "authentication failed"));
        let client_id = find_header(headers, auth::CLIENT_ID).unwrap_or(LEGACY_CLIENT_ID);
        let client = self
            .state
            .find_client(client_id)
            .map_err(|error| {
                eprintln!("barged: cannot read paired clients: {error}");
                (500, failure("internal", "cannot read paired clients"))
            })?
            .ok_or_else(refused)?;
        let key = client.key_bytes().ok_or_else(|| {
            eprintln!("barged: stored key for client {:?} is invalid", client.id);
            (500, failure("internal", "invalid stored client key"))
        })?;
        let timestamp = find_header(headers, auth::TIMESTAMP).ok_or_else(refused)?;
        let nonce = find_header(headers, auth::NONCE).ok_or_else(refused)?;
        let signature = find_header(headers, auth::SIGNATURE).ok_or_else(refused)?;
        let seconds: u64 = timestamp.parse().map_err(|_| refused())?;
        let now = self.clock.now_unix_ms() / 1000;
        if seconds.abs_diff(now) > 60
            || auth::decode(nonce, 16).is_none()
            || auth::decode(signature, 32).is_none()
        {
            return Err(refused());
        }
        Ok(ValidatedLanHeaders {
            client,
            key,
            timestamp,
            seconds,
            now,
            nonce,
            signature,
        })
    }

    fn precheck_lan_headers(
        &self,
        headers: &[(String, String)],
    ) -> std::result::Result<(), Refusal> {
        self.validate_lan_headers(headers).map(|_| ())
    }

    fn authorize_caller(
        &self,
        request: &Request,
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        self.authorize_caller_digest(
            &request.method,
            &request.url,
            &request.headers,
            &auth::hex(&Sha256::digest(request.body.as_bytes())),
            peer,
            surface,
        )
    }

    fn authorize_caller_digest(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        sha256: &str,
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        let tailnet = || {
            self.authorize(peer).map(|node| AuthorizedCaller {
                node,
                response_mac: None,
            })
        };
        match surface {
            Surface::Lan => self.authorize_lan_digest(method, url, headers, sha256),
            Surface::Tailnet if self.has_lan() => self
                .authorize_lan_digest(method, url, headers, sha256)
                .or_else(|_| tailnet()),
            Surface::Tailnet => {
                let mut caller = tailnet()?;
                // A tailnet-only listener still requires whois. A valid
                // paired key also lets it authenticate the response.
                if headers_have_auth(headers) {
                    caller.response_mac = self
                        .authorize_lan_digest(method, url, headers, sha256)?
                        .response_mac;
                }
                Ok(caller)
            }
        }
    }

    fn authorize(&self, peer: Option<SocketAddr>) -> std::result::Result<PeerNode, Refusal> {
        let Some(peer) = peer else {
            return Err((
                403,
                failure("not_authorized", "the request carries no peer address"),
            ));
        };
        let node = self.peers.identify(peer).map_err(|error| {
            (
                403,
                failure(
                    "not_authorized",
                    format!("cannot identify the caller at {peer}: {error}"),
                ),
            )
        })?;
        if !self.allowlist.accepts(&node) {
            return Err((
                403,
                failure(
                    "not_authorized",
                    format!(
                        "node {:?} ({}) is not on the allowlist",
                        node.name, node.stable_id
                    ),
                ),
            ));
        }
        Ok(node)
    }

    fn authorize_lan_digest(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        sha256: &str,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        let refused = || (401, failure("not_authorized", "authentication failed"));
        let lan = self.validate_lan_headers(headers)?;
        if !auth::verify_digest(
            &lan.key,
            method,
            url,
            lan.timestamp,
            lan.nonce,
            sha256,
            lan.signature,
        ) {
            return Err(refused());
        }
        let replay_key = format!("{}:{}", lan.client.id, lan.nonce);
        let mut nonces = self
            .nonces
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        nonces.retain(|_, expiry| *expiry >= lan.now);
        if nonces.contains_key(&replay_key) || nonces.len() >= 10000 {
            return Err(refused());
        }
        nonces.insert(replay_key, lan.seconds.saturating_add(60));
        Ok(AuthorizedCaller {
            node: PeerNode::new(lan.client.id, lan.client.name),
            response_mac: Some(auth::ResponseMac::new(&lan.key, lan.signature)),
        })
    }
}

impl fmt::Debug for Daemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Daemon")
            .field("listen", &self.listen)
            .field("machine_id", &self.state.machine_id())
            .field("allowlist", &self.allowlist)
            .field("serving", &self.serving)
            .field("pending", &self.controller.pending())
            .field("runs_enabled", &self.runs.is_enabled())
            .finish_non_exhaustive()
    }
}

/// The endpoints that decide a pairing.
#[derive(Debug, Clone, Copy)]
enum PairRoute<'a> {
    Pending,
    Approve(&'a str),
    Deny(&'a str),
}

impl<'a> PairRoute<'a> {
    fn parse(path: &'a str) -> Option<Self> {
        let rest = path.strip_prefix("/v1/pair/")?;
        if rest == "pending" {
            return Some(Self::Pending);
        }
        let (id, action) = rest.split_once('/')?;
        if !valid_segment(id) {
            return None;
        }
        match action {
            "approve" => Some(Self::Approve(id)),
            "deny" => Some(Self::Deny(id)),
            _ => None,
        }
    }
}

/// A TCP or Unix connection a request is read from.
trait Connection: Read + Write {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl Connection for TcpStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
}

impl Connection for UnixStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, timeout)
    }
}

/// A refusal: the HTTP status and the error document to send.
type Refusal = (u16, String);
type Answer = std::result::Result<(u16, String), Refusal>;

enum Handled {
    Json(u16, String),
    Stream(String, StreamAttach),
    ServiceLogs(String, LogChunk),
    /// A retained output's bytes, sent as they are read.
    File(RetainedOutput),
}

type RouteOutcome = std::result::Result<Handled, Refusal>;

impl Daemon {
    pub fn new(
        config: &Config,
        controller: PowerController,
        peers: Arc<dyn PeerLookup>,
        clock: Arc<dyn Clock>,
    ) -> crate::Result<Self> {
        let state_dir = config.resolved_state_dir();
        let display_name = config.display_name();
        let state = DaemonState::open(
            state_dir.clone(),
            config.key_path().as_deref(),
            clock.now_unix_ms(),
        )?;
        let runs_manager = RunManager::new(&config.runs, display_name.clone(), Arc::clone(&clock))
            .with_power(controller.clone())
            .with_keep_awake_after_s(config.power.keep_awake_after_s)
            .with_state_dir(state_dir)
            .with_private_paths(config.private_paths())
            .with_sealing_key(
                state.machine_id().to_string(),
                Arc::clone(state.sealing_key()),
            )
            .with_labels(config.labels.clone())
            .with_service_environment()?;
        let runs = Arc::new(runs_manager);
        let tailnet_listen = config.tailscale.as_ref().map(|block| block.listen);
        let load_probe = Arc::new(SystemLoadProbe::with_presence(
            config.resolved_presence(),
            Arc::clone(&clock),
        ));
        let mut daemon = Self {
            listen: config.listen,
            display_name,
            hosts: config.hosts.clone(),
            control: config.control_settings()?,
            controller,
            peers,
            allowlist: config.allowlist(),
            clock,
            state: Arc::new(state),
            pairing: Arc::new(PairingStore::default()),
            refuse_legacy_pairing: config.refuse_legacy_pairing,
            network: Arc::new(SystemNetworkLookup),
            notifier: default_notifier(),
            advertiser: default_advertiser(),
            serving: config.serving(),
            tailnet_listen,
            tailnet: None,
            node_status: (config.serving() == Serving::Tailnet).then(|| {
                Box::new(TailscaleStatus::new(config.tailnet_socket())) as Box<dyn TailnetStatus>
            }),
            nonces: Arc::new(Mutex::new(HashMap::new())),
            runs,
            offloop_in_flight: Arc::new(AtomicUsize::new(0)),
            load_probe,
            load_cache: Mutex::new(None),
            presence: Arc::new(Mutex::new(PresenceControls::default())),
            presence_config: config.resolved_presence(),
            idle_suspend_after_s: config.power.idle_suspend_after_s,
            idle_suspend: Mutex::new(None),
            admission: Arc::new(Mutex::new(())),
        };
        daemon.tailnet = tailnet_listen.map(|listen| {
            Mutex::new(TailnetSide::new(
                listen,
                config.listen.port(),
                Box::new(TailscaleStatus::new(config.tailnet_socket())),
                Timing::default(),
            ))
        });
        Ok(daemon)
    }

    /// Replace how the tailnet side asks tailscaled about this node, and how it
    /// paces its checks. Tests use this; a daemon in production keeps tailscaled.
    pub fn with_tailnet(mut self, status: Box<dyn TailnetStatus>, timing: Timing) -> Self {
        if let Some(listen) = self.tailnet_listen {
            let lan_port = self.listen.port();
            self.tailnet = Some(Mutex::new(TailnetSide::new(
                listen, lan_port, status, timing,
            )));
        } else if self.serving == Serving::Tailnet {
            self.node_status = Some(status);
        }
        self
    }

    /// The tailnet listener's bound address, once it is up.
    pub fn tailnet_address(&self) -> Option<SocketAddr> {
        self.tailnet.as_ref().and_then(|side| lock(side).bound())
    }

    /// What tailscaled last reported for this node, when the tailnet side is up.
    fn tailnet_identity(&self) -> Option<TailnetSelf> {
        self.tailnet
            .as_ref()
            .and_then(|side| lock(side).identity().cloned())
    }

    /// Whether this daemon has a LAN half: pairing, mDNS and HMAC clients.
    fn has_lan(&self) -> bool {
        matches!(self.serving, Serving::Lan | Serving::Both)
    }

    /// The surface the primary listener serves: the tailnet address in the
    /// tailnet-only shape, the LAN address otherwise.
    fn primary_surface(&self) -> Surface {
        match self.serving {
            Serving::Tailnet => Surface::Tailnet,
            Serving::Lan | Serving::Both => Surface::Lan,
        }
    }

    pub fn with_network(mut self, network: Arc<dyn NetworkLookup>) -> Self {
        self.network = network;
        self
    }

    pub fn with_notifier(mut self, notifier: Arc<dyn PairingNotifier>) -> Self {
        self.notifier = notifier;
        self
    }

    pub fn with_advertiser(mut self, advertiser: Arc<dyn MdnsAdvertiser>) -> Self {
        self.advertiser = advertiser;
        self
    }

    /// Replace the remote-run executor. Tests use this to inject a temporary
    /// Barge account and host environment.
    pub fn with_runs(mut self, runs: Arc<RunManager>) -> Self {
        self.runs = runs;
        self
    }

    /// Replace how the daemon samples live load metrics for `GET /v1/state`.
    pub fn with_load_probe(mut self, probe: Arc<dyn LoadProbe>) -> Self {
        self.load_probe = probe;
        self.load_cache = Mutex::new(None);
        self
    }

    /// Validate runtime prerequisites (such as a configured `runs.image` in
    /// podman) before binding listeners.
    pub fn validate_startup(&self) -> crate::Result<()> {
        self.runs.validate_startup()
    }

    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    /// Where a LAN daemon serves its local control socket.
    pub fn control_socket(&self) -> &Path {
        &self.control.socket
    }

    /// Bind the control socket for a LAN daemon, the only shape that pairs.
    /// One the operator configured must work; the default only warns.
    fn bind_control(&self) -> crate::Result<Option<ControlSocket>> {
        if !self.has_lan() {
            return Ok(None);
        }
        match ControlSocket::bind(&self.control.socket, self.control.owner) {
            Ok(socket) => Ok(Some(socket)),
            Err(error) if self.control.configured => Err(error),
            Err(error) => {
                eprintln!("barged: warning: {error}; local pairing approval is unavailable");
                Ok(None)
            }
        }
    }

    pub fn state_store(&self) -> &DaemonState {
        &self.state
    }

    /// Bind the configured address. A wildcard bind is refused by the config,
    /// so the socket is reachable only where it was named.
    pub fn bind(&self) -> crate::Result<TcpListener> {
        let listener = TcpListener::bind(self.listen)
            .map_err(|error| Error::new(format!("cannot bind {}: {error}", self.listen)))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| Error::new(format!("cannot configure listener: {error}")))?;
        Ok(listener)
    }

    /// Bind the configured address and, when serving a specific LAN address,
    /// also bind loopback on the same port so local clients can reach
    /// `127.0.0.1:<port>`. A loopback caller is trusted no more than a LAN
    /// one; local approval uses the control socket. The tailnet
    /// listener is not bound here: it comes up from the serving loop, so a
    /// tailscaled that is not running yet does not stop the LAN half.
    pub fn bind_all(&self) -> crate::Result<Vec<TcpListener>> {
        let primary = self.bind()?;
        let mut listeners = Vec::new();
        if self.has_lan() && !self.listen.ip().is_loopback() && !self.listen.ip().is_unspecified() {
            if let Ok(local_addr) = primary.local_addr() {
                let loopback = match local_addr.ip() {
                    IpAddr::V4(_) => {
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_addr.port())
                    }
                    IpAddr::V6(_) => {
                        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), local_addr.port())
                    }
                };
                match TcpListener::bind(loopback)
                    .and_then(|sock| sock.set_nonblocking(true).map(|()| sock))
                {
                    Ok(sock) => listeners.push(sock),
                    Err(error) => eprintln!(
                        "barged: warning: cannot bind localhost listener {loopback}: {error}"
                    ),
                }
            }
        }
        listeners.insert(0, primary);
        Ok(listeners)
    }

    /// Serve one listener until `running` clears.
    pub fn serve(&self, listener: TcpListener, running: &AtomicBool) -> crate::Result<()> {
        self.serve_all(vec![listener], running)
    }

    /// Serve all listeners until `running` clears, and the tailnet listener
    /// when the config names one. The first listener is the primary address;
    /// the rest (loopback, for local approval UIs) are LAN. Advertises via
    /// mDNS when there is a LAN half.
    pub fn serve_all(
        &self,
        listeners: Vec<TcpListener>,
        running: &AtomicBool,
    ) -> crate::Result<()> {
        let tunnels = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("barged-tunnels")
            .enable_io()
            .enable_time()
            .build()
            .map_err(|error| Error::new(format!("cannot start service tunnel worker: {error}")))?;
        let control = self.bind_control()?;
        self.check_tailnet(Instant::now());
        let _mdns = self.start_mdns(listeners.first());
        let primary = self.primary_surface();
        while running.load(Ordering::SeqCst) {
            let mut accepted_any = false;
            self.check_tailnet(Instant::now());
            for (index, listener) in listeners.iter().enumerate() {
                let surface = if index == 0 { primary } else { Surface::Lan };
                match listener.accept() {
                    Ok((stream, peer)) => {
                        accepted_any = true;
                        self.handle(stream, peer, surface, tunnels.handle());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        return Err(Error::new(format!("cannot accept a request: {error}")))
                    }
                }
            }
            if let Some(socket) = &control {
                if let Some(stream) = socket.accept().map_err(|error| {
                    Error::new(format!("cannot accept a control request: {error}"))
                })? {
                    accepted_any = true;
                    self.handle_control(socket, stream);
                }
            }
            if let Some((stream, peer)) = self.accept_tailnet()? {
                accepted_any = true;
                self.handle(stream, peer, Surface::Tailnet, tunnels.handle());
            }
            if !accepted_any {
                std::thread::sleep(ACCEPT_POLL);
            }
        }
        self.stop_idle_suspend();
        self.runs.shutdown(RUN_SHUTDOWN_WAIT);
        Ok(())
    }

    /// Start handing idle suspend back to the desktop when the last keep-awake
    /// lock drops.
    ///
    /// Does nothing when the hand-back is disabled
    /// (`power.idle_suspend_after_s` is 0), when no component holds keep-awake
    /// locks, or when this build cannot perform power actions, such as macOS.
    /// There barged takes no idle-sleep assertion, so the desktop keeps its own
    /// idle behavior and there is nothing to hand back.
    pub fn start_idle_suspend(&self) {
        if !self.runs.keeps_awake() || self.idle_suspend_after_s == Some(0) {
            return;
        }
        let runs = Arc::clone(&self.runs);
        let presence = Arc::clone(&self.presence);
        let work = Arc::new(move |now_unix_ms: u64| {
            let (runs, services) = runs.awake_work();
            let mut controls = lock(&presence);
            controls
                .holds
                .retain(|_, hold| hold.until_unix_ms > now_unix_ms);
            Work {
                runs,
                services,
                presence_holds: controls.holds.len(),
            }
        });
        // Presence files carry the desktop's policy in a managed install; a
        // workstation unit reads it from the session it runs in instead.
        let policy = self
            .presence_config
            .is_none()
            .then(crate::presence::desktop_idle_policy)
            .flatten();
        let Some(handback) = Handback::start(
            Arc::clone(&self.clock),
            self.controller.clone(),
            HandbackSettings {
                presence: self.presence_config.clone(),
                explicit_threshold_s: self.idle_suspend_after_s,
                policy,
                work,
                admission: Arc::clone(&self.admission),
            },
        ) else {
            return;
        };
        self.runs.on_lock_release(handback.release_notifier());
        let previous = lock(&self.idle_suspend).replace(handback);
        if let Some(previous) = previous {
            previous.stop();
        }
    }

    /// Stop the idle-suspend hand-back. It never suspends after this returns.
    pub fn stop_idle_suspend(&self) {
        if let Some(handback) = lock(&self.idle_suspend).take() {
            handback.stop();
        }
    }

    /// Let the tailnet side bind, rebind or retry if its time has come.
    fn check_tailnet(&self, now: Instant) {
        if let Some(side) = &self.tailnet {
            lock(side).check(now);
        }
    }

    /// The next tailnet connection, if one is waiting. The side's lock is
    /// released before the request runs: answering it reads the same side.
    fn accept_tailnet(&self) -> crate::Result<Option<(TcpStream, SocketAddr)>> {
        let Some(side) = &self.tailnet else {
            return Ok(None);
        };
        let side = lock(side);
        let Some(listener) = side.listener() else {
            return Ok(None);
        };
        match listener.accept() {
            Ok(pair) => Ok(Some(pair)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(Error::new(format!(
                "cannot accept a tailnet request: {error}"
            ))),
        }
    }

    fn start_mdns(&self, primary: Option<&TcpListener>) -> Option<Box<dyn MdnsRegistration>> {
        if !self.has_lan() {
            return None;
        }
        let port = primary
            .and_then(|l| l.local_addr().ok())
            .map(|a| a.port())
            .unwrap_or_else(|| self.listen.port());
        let info = self.network.interface_for(self.listen.ip());
        let mut txt = vec![
            ("id".to_string(), self.state.machine_id().to_string()),
            ("name".to_string(), self.display_name.clone()),
            ("mode".to_string(), "lan".to_string()),
            ("version".to_string(), "1".to_string()),
        ];
        if let Some(name) = self.tailnet_identity().and_then(|node| node.dns_name) {
            txt.push(("tailscale".to_string(), name));
        }
        let service = ServiceAdvertisement {
            service_type: "_barged._tcp".to_string(),
            instance_name: self.display_name.clone(),
            port,
            address: self.listen.ip(),
            interface_index: info.interface_index,
            txt,
        };
        match self.advertiser.advertise(&service) {
            Ok(registration) => Some(registration),
            Err(error) => {
                eprintln!("barged: mDNS advertisement unavailable: {error}");
                None
            }
        }
    }

    fn auth_context(&self) -> AuthContext {
        AuthContext {
            peers: Arc::clone(&self.peers),
            allowlist: self.allowlist.clone(),
            clock: Arc::clone(&self.clock),
            state: Arc::clone(&self.state),
            serving: self.serving,
            nonces: Arc::clone(&self.nonces),
        }
    }

    fn handle(
        &self,
        mut stream: TcpStream,
        peer: SocketAddr,
        surface: Surface,
        tunnels: &tokio::runtime::Handle,
    ) {
        let head = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_read_timeout(Some(READ_TIMEOUT)))
            .and_then(|()| stream.set_write_timeout(Some(READ_TIMEOUT)))
            .map_err(|e| (400, failure("bad_request", e.to_string())))
            .and_then(|()| read_request_head(&mut stream));
        let head = match head {
            Ok(head) => head,
            Err((status, body)) => {
                write_json_response(&mut stream, status, &body);
                return;
            }
        };

        if let Err((status, body)) = self.refuse_browser(&head.headers) {
            write_json_response(&mut stream, status, &body);
            return;
        }

        // Run potentially large or git-invoking run endpoints off the accept
        // loop so a slow upload or commit probe never stalls `/v1/state`,
        // power actions, cancel requests or pairing approvals.
        let path = head.url.split(['?', '#']).next().unwrap_or("");
        if let Some((id, port)) = services::connect_path(path) {
            let mut response_mac = None;
            match self.prepare_service_tunnel(&head, (peer, surface), id, port, &mut response_mac) {
                Ok(tunnel) => {
                    tunnels.spawn(services::connect(stream, head, tunnel, response_mac));
                }
                Err((status, body)) => {
                    write_authenticated_json(&mut stream, status, &body, response_mac.as_ref())
                }
            }
            return;
        }
        if head.method == "POST"
            && matches!(
                path,
                "/v1/runs/upload" | "/v1/runs/have" | source_upload::PATH
            )
        {
            self.handle_offloop_run(stream, head, peer, surface);
            return;
        }

        let max_body = if head.method == "POST"
            && (matches!(path, "/v1/runs/start" | "/v1/services/start")
                || (path.starts_with("/v1/runs/") && path.ends_with("/git-credential")))
        {
            MAX_RUN_CONTROL_BODY
        } else {
            MAX_BODY
        };
        let framed_service_logs = head
            .url
            .split_once('?')
            .is_some_and(|(_, query)| query == "mac=1");
        let deadline = head.deadline;
        let mut response_mac = None;
        let local = stream.local_addr().ok();
        let result = read_request_body(&mut stream, head, max_body, deadline).and_then(|request| {
            self.dispatch(&request, Some(peer), surface, local, &mut response_mac)
        });
        match result {
            Ok(Handled::Stream(request_id, attach)) => {
                let runs = Arc::clone(&self.runs);
                std::thread::spawn(move || {
                    stream_run_response(stream, runs, request_id, attach, response_mac);
                });
            }
            Ok(Handled::ServiceLogs(id, first)) => {
                let runs = Arc::clone(&self.runs);
                std::thread::spawn(move || {
                    services::stream_logs(
                        stream,
                        &runs,
                        &id,
                        first,
                        response_mac,
                        framed_service_logs,
                    )
                });
            }
            Ok(Handled::File(output)) => {
                // A large output would stall the accept loop, so it streams on
                // its own thread.
                std::thread::spawn(move || stream_output_response(stream, output, response_mac));
            }
            Ok(Handled::Json(status, body)) | Err((status, body)) => {
                write_authenticated_json(&mut stream, status, &body, response_mac.as_ref());
            }
        }
    }

    fn handle_offloop_run(
        &self,
        mut stream: TcpStream,
        head: RequestHead,
        peer: SocketAddr,
        surface: Surface,
    ) {
        let auth = self.auth_context();
        if let Err((status, body)) = auth.precheck_caller(&head.headers, Some(peer), surface) {
            write_json_response(&mut stream, status, &body);
            return;
        }
        if !self.runs.is_enabled() {
            let (status, body) = run_refusal(RunError::Disabled);
            write_json_response(&mut stream, status, &body);
            return;
        }
        let Some(guard) = OffloopGuard::try_acquire(&self.offloop_in_flight) else {
            let body = failure(
                "service_unavailable",
                "too many concurrent upload or have requests",
            );
            write_json_response(&mut stream, 503, &body);
            return;
        };
        let runs = Arc::clone(&self.runs);
        std::thread::spawn(move || {
            let _guard = guard;
            let mut response_mac = None;
            let path = head.url.split(['?', '#']).next().unwrap_or("");
            let answer = if path == source_upload::PATH {
                handle_binary_upload(
                    &runs,
                    &auth,
                    &head,
                    &mut stream,
                    (peer, surface),
                    &mut response_mac,
                )
            } else {
                let is_upload = path == "/v1/runs/upload";
                let (max_body, deadline) = if is_upload {
                    (MAX_UPLOAD_BODY, Instant::now() + UPLOAD_READ_TIMEOUT)
                } else {
                    (MAX_BODY, head.deadline)
                };
                read_request_body(&mut stream, head, max_body, deadline).and_then(|request| {
                    auth.authorize_caller(&request, Some(peer), surface)?
                        .authenticate_response(&mut response_mac);
                    if is_upload {
                        handle_runs_upload(&runs, &request.body)
                    } else {
                        let source = request.url.split_once('?').is_some_and(|(_, query)| {
                            query.split(['&', '#']).any(|item| item == "source=1")
                        });
                        handle_runs_have(&runs, &request.body, source)
                    }
                })
            };
            let (status, body) = answer.unwrap_or_else(|refusal| refusal);
            write_authenticated_json(&mut stream, status, &body, response_mac.as_ref());
        });
    }

    #[cfg(test)]
    fn route(&self, request: &Request, peer: Option<SocketAddr>, surface: Surface) -> Answer {
        match self.dispatch(request, peer, surface, None, &mut None)? {
            Handled::Json(status, body) => Ok((status, body)),
            Handled::Stream(_, _) | Handled::ServiceLogs(_, _) | Handled::File(_) => {
                Ok((200, String::new()))
            }
        }
    }

    fn dispatch(
        &self,
        request: &Request,
        peer: Option<SocketAddr>,
        surface: Surface,
        local: Option<SocketAddr>,
        response_mac: &mut Option<auth::ResponseMac>,
    ) -> RouteOutcome {
        let body = &request.body;
        let url = request.url.to_string();
        let path = url.split(['?', '#']).next().unwrap_or("").to_string();
        let opts_in = |flag| {
            url.split_once('?')
                .is_some_and(|(_, query)| query.split(['&', '#']).any(|item| item == flag))
        };
        let request_load = opts_in("load=1");
        let request_image = request_load || opts_in("image=1");
        let request_runs = opts_in("runs=1");
        let request_power = opts_in("power=1");
        let method = request.method.as_str();

        if path == "/v1/control-socket" {
            require_lan_surface(surface)?;
            return match method {
                "GET" => self
                    .control_location(peer)
                    .map(|(s, b)| Handled::Json(s, b)),
                _ => Err(method_not_allowed(path, method)),
            };
        }

        if path == "/v1/pair" {
            require_lan_surface(surface)?;
            return match method {
                "POST" => self.pair_start(body).map(|(s, b)| Handled::Json(s, b)),
                _ => Err(method_not_allowed(path, method)),
            };
        }

        if let Some(route) = PairRoute::parse(&path) {
            require_lan_surface(surface)?;
            self.authorize_signed(request)?
                .authenticate_response(response_mac);
            return self.pair_route(route, method, &path, body);
        }

        if let Some(rest) = path.strip_prefix("/v1/pair/") {
            require_lan_surface(surface)?;
            if let Some(id) = rest.strip_suffix("/reveal").filter(|id| valid_segment(id)) {
                return match method {
                    "POST" => self.pair_reveal(id, body).map(|(s, b)| Handled::Json(s, b)),
                    _ => Err(method_not_allowed(path, method)),
                };
            }
            if valid_segment(rest) {
                return match method {
                    "GET" => self.pair_status(rest).map(|(s, b)| Handled::Json(s, b)),
                    _ => Err(method_not_allowed(path, method)),
                };
            }
        }

        let caller = self
            .authorize_caller(request, peer, surface)?
            .authenticate_response(response_mac);

        if path == "/v1/clients" {
            require_lan_surface(surface)?;
            return match method {
                "GET" => self.list_clients().map(|(s, b)| Handled::Json(s, b)),
                _ => Err(method_not_allowed(path, method)),
            };
        }

        if let Some(client_id) = path.strip_prefix("/v1/clients/") {
            if valid_segment(client_id) {
                require_lan_surface(surface)?;
                return match method {
                    "DELETE" => self
                        .revoke_client(client_id)
                        .map(|(s, b)| Handled::Json(s, b)),
                    _ => Err(method_not_allowed(path, method)),
                };
            }
        }

        if let Some(outcome) = self
            .dispatch_services(method, &path, body)
            .or_else(|| self.dispatch_runs(method, &path, body))
        {
            return outcome;
        }

        let answer = match (method, path.as_str()) {
            ("GET", "/v1/state") => self.state_answer(
                request_load,
                request_image,
                request_runs,
                request_power,
                response_mac.is_some(),
                local.filter(|_| surface == Surface::Lan && response_mac.is_some()),
            ),
            ("POST", "/v1/presence/hold") => self.presence_hold(body, &caller),
            ("POST", "/v1/presence/release") => self.presence_release(body, &caller),
            ("POST", "/v1/presence/allow") => self.presence_allow(body),
            ("POST", "/v1/presence/auto") => self.presence_auto(body),
            ("POST", "/v1/power") => self.power(body, &caller),
            ("POST", "/v1/power/cancel") => self.cancel(body),
            (
                _,
                known @ ("/v1/state"
                | "/v1/power"
                | "/v1/power/cancel"
                | "/v1/presence/hold"
                | "/v1/presence/release"
                | "/v1/presence/allow"
                | "/v1/presence/auto"),
            ) => Err(method_not_allowed(known.to_string(), method)),
            (_, other) => Err((
                404,
                failure("not_found", format!("{other} is not an endpoint")),
            )),
        }?;
        Ok(Handled::Json(answer.0, answer.1))
    }

    fn dispatch_runs(&self, method: &str, path: &str, body: &str) -> Option<RouteOutcome> {
        // `POST /v1/runs/have` and `POST /v1/runs/upload` are handled off-loop
        // in `handle_offloop_run`; other methods on those paths return 405 here.
        if matches!(
            path,
            "/v1/runs/have" | "/v1/runs/upload" | source_upload::PATH
        ) {
            return Some(Err(method_not_allowed(path.to_string(), method)));
        }
        if path == "/v1/runs/start" {
            return Some(match method {
                "POST" => self.runs_start(body).map(|(s, b)| Handled::Json(s, b)),
                _ => Err(method_not_allowed(path.to_string(), method)),
            });
        }
        if let Some(rest) = path.strip_prefix("/v1/runs/outputs/") {
            if let Some((run_id, index)) = rest.split_once('/') {
                if valid_segment(run_id) && valid_segment(index) {
                    return Some(match method {
                        "GET" => self.runs_fetch_output(run_id, index),
                        _ => Err(method_not_allowed(path.to_string(), method)),
                    });
                }
            }
            return None;
        }
        if let Some(log_id) = path.strip_prefix("/v1/runs/logs/") {
            if valid_segment(log_id) {
                return Some(match method {
                    "GET" => self
                        .runs_fetch_log(log_id)
                        .map(|(s, b)| Handled::Json(s, b)),
                    _ => Err(method_not_allowed(path.to_string(), method)),
                });
            }
            return None;
        }
        if let Some(rest) = path.strip_prefix("/v1/runs/") {
            if let Some(id) = rest.strip_suffix("/stream") {
                if valid_segment(id) {
                    return Some(match method {
                        "GET" => self
                            .runs
                            .attach_stream(id)
                            .map(|attach| Handled::Stream(id.to_string(), attach))
                            .map_err(run_refusal),
                        _ => Err(method_not_allowed(path.to_string(), method)),
                    });
                }
            }
            if let Some(id) = rest.strip_suffix("/cancel") {
                if valid_segment(id) {
                    return Some(match method {
                        "POST" => self.runs_cancel(id, body).map(|(s, b)| Handled::Json(s, b)),
                        _ => Err(method_not_allowed(path.to_string(), method)),
                    });
                }
            }
            if let Some(id) = rest.strip_suffix("/git-credential") {
                if valid_segment(id) {
                    return Some(match method {
                        "POST" => self
                            .runs_git_credential(id, body)
                            .map(|(s, b)| Handled::Json(s, b)),
                        _ => Err(method_not_allowed(path.to_string(), method)),
                    });
                }
            }
            if let Some(id) = rest.strip_suffix("/result") {
                if valid_segment(id) {
                    return Some(match method {
                        "GET" => self.runs_result(id).map(|(s, b)| Handled::Json(s, b)),
                        _ => Err(method_not_allowed(path.to_string(), method)),
                    });
                }
            }
        }
        None
    }

    /// Who may call, by the surface the request arrived on. On the LAN a
    /// signed request is a paired client. On the tailnet a paired client's
    /// signature counts too (when this daemon has a LAN half to pair on), and
    /// anything else must be on the allowlist, as it always was.
    fn authorize_caller(
        &self,
        request: &Request,
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        self.auth_context().authorize_caller(request, peer, surface)
    }

    /// Pairing decisions over TCP need a paired client's signature, wherever
    /// the connection came from.
    fn authorize_signed(
        &self,
        request: &Request,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        self.auth_context().authorize_lan_digest(
            &request.method,
            &request.url,
            &request.headers,
            &auth::hex(&Sha256::digest(request.body.as_bytes())),
        )
    }

    /// Answer a pairing decision endpoint for a caller already authorized.
    fn pair_route(
        &self,
        route: PairRoute<'_>,
        method: &str,
        path: &str,
        body: &str,
    ) -> RouteOutcome {
        let answer = match (route, method) {
            (PairRoute::Pending, "GET") => self.pair_pending(),
            (PairRoute::Approve(id), "POST") => self.pair_approve(id, body),
            (PairRoute::Deny(id), "POST") => self.pair_deny(id, body),
            _ => Err(method_not_allowed(path.to_string(), method)),
        };
        answer.map(|(status, body)| Handled::Json(status, body))
    }

    #[cfg(test)]
    fn authorize(&self, peer: Option<SocketAddr>) -> std::result::Result<PeerNode, Refusal> {
        self.auth_context().authorize(peer)
    }

    fn sampled_load(&self, now_unix_ms: u64) -> Option<MachineLoad> {
        let mut cache = lock(&self.load_cache);
        if let Some(entry) = cache.as_ref() {
            if now_unix_ms >= entry.observed_at_unix_ms
                && now_unix_ms - entry.observed_at_unix_ms < LOAD_CACHE_TTL_MS
            {
                return entry.load.clone();
            }
        }
        let sampled = self
            .load_probe
            .sample(&self.controller)
            .filter(|load| !load.is_empty());
        *cache = Some(CachedLoad {
            observed_at_unix_ms: now_unix_ms,
            load: sampled.clone(),
        });
        sampled
    }

    fn state_answer(
        &self,
        include_load: bool,
        include_image: bool,
        include_runs: bool,
        include_power: bool,
        signed: bool,
        lan_endpoint: Option<SocketAddr>,
    ) -> Answer {
        let now = self.clock.now_unix_ms();
        let info = self.network.interface_for(self.listen.ip());
        let tailnet = self.tailnet_identity();
        let mut state = State::new(PowerState::Awake, now)
            .with_pending(self.controller.pending())
            .with_machine_id(self.state.machine_id().to_string())
            .with_mac(info.mac)
            .with_broadcast(info.broadcast)
            .with_tailscale(
                tailnet.as_ref().and_then(|node| node.dns_name.clone()),
                tailnet.and_then(|node| node.ipv4),
            );
        state.lan_endpoint = lan_endpoint;
        if include_load {
            state = state.with_load(self.load_with_presence(now));
        }
        if include_image {
            state = state.with_run_image(self.runs.run_image());
        }
        if signed || include_runs {
            state.sealing_public_key = Some(self.state.sealing_public_key_hex());
        }
        if include_runs {
            state.run_mounts = self.runs.mounts().to_vec();
            state.mode = self.runs.mode();
            state.labels = self.runs.labels().to_vec();
            state.active_runs = Some(u32::try_from(self.runs.active_runs()).unwrap_or(u32::MAX));
            state.power_supported = Some(self.controller.supported());
            if self.runs.is_enabled() {
                state.run_capabilities = vec![
                    "cwd".to_string(),
                    "submodules".to_string(),
                    "env_places".to_string(),
                    "images".to_string(),
                ];
                state.run_images = self.runs.image_profiles().cloned().collect();
                let services = self.runs.list_services().map_err(run_refusal)?;
                state.max_services = Some(services.max_services);
                state.services = services.services;
            }
        }
        if include_power {
            state = state.with_keep_awake_until(self.runs.keep_awake_until_unix_ms());
        }
        Ok((200, encode(&state)?))
    }

    fn load_with_presence(&self, now: u64) -> Option<MachineLoad> {
        // Manual controls apply to each response so changes and expiry bypass the probe cache.
        let mut load = self.sampled_load(now);
        let mut presence = lock(&self.presence);
        presence.holds.retain(|_, hold| hold.until_unix_ms > now);
        presence.allow_until_unix_ms = presence.allow_until_unix_ms.filter(|until| *until > now);
        if let Some(hold) = presence
            .holds
            .values()
            .max_by_key(|hold| hold.until_unix_ms)
        {
            let load = load.get_or_insert_with(MachineLoad::default);
            load.user_active = Some(true);
            load.user_active_source = UserActivitySource::IdleMonitor;
            load.user_active_via = Some("hold".to_string());
            load.presence_source = None;
            load.presence_hold = Some(hold.clone());
        } else if let Some(until) = presence.allow_until_unix_ms {
            let load = load.get_or_insert_with(MachineLoad::default);
            load.user_active = Some(false);
            load.user_active_via = None;
            load.presence_source = None;
            load.presence_override = true;
            load.presence_override_expires_at_unix_ms = Some(until);
        }
        load
    }

    fn presence_hold(&self, body: &str, caller: &PeerNode) -> Answer {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Request {
            ttl_s: u64,
            reason: String,
        }
        let request: Request = self.document(body)?;
        if !(30..=900).contains(&request.ttl_s) {
            return Err((
                400,
                failure("bad_request", "ttl_s must be between 30 and 900"),
            ));
        }
        if request.reason.len() > 200 || request.reason.chars().any(char::is_control) {
            return Err((
                400,
                failure(
                    "bad_request",
                    "reason must be at most 200 bytes and contain no control characters",
                ),
            ));
        }
        let now = self.clock.now_unix_ms();
        let until = now.saturating_add(request.ttl_s * 1000);
        let mut presence = lock(&self.presence);
        presence.holds.retain(|_, hold| hold.until_unix_ms > now);
        presence.allow_until_unix_ms = None;
        presence.holds.insert(
            caller.stable_id.clone(),
            PresenceHold {
                until_unix_ms: until,
                reason: request.reason,
                client: caller.name.clone(),
            },
        );
        presence_result(Some(until))
    }

    fn presence_release(&self, body: &str, caller: &PeerNode) -> Answer {
        let _: EmptyPresenceRequest = self.document(body)?;
        lock(&self.presence).holds.remove(&caller.stable_id);
        presence_result(None)
    }

    fn presence_allow(&self, body: &str) -> Answer {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Request {
            #[serde(default = "default_ttl")]
            ttl_s: u64,
        }
        const fn default_ttl() -> u64 {
            DEFAULT_PRESENCE_ALLOW_TTL_S
        }
        let request: Request = self.document(body)?;
        let ttl_s = request.ttl_s;
        if !PRESENCE_ALLOW_TTL_S.contains(&ttl_s) {
            return Err((
                400,
                failure(
                    "bad_request",
                    format!(
                        "ttl_s must be between {} and {}",
                        PRESENCE_ALLOW_TTL_S.start(),
                        PRESENCE_ALLOW_TTL_S.end()
                    ),
                ),
            ));
        }
        let mut presence = lock(&self.presence);
        let now = self.clock.now_unix_ms();
        presence.holds.retain(|_, hold| hold.until_unix_ms > now);
        if !presence.holds.is_empty() {
            return Err((
                409,
                failure("presence_held", "a client presence hold is active"),
            ));
        }
        let until = now.saturating_add(ttl_s * 1000);
        presence.allow_until_unix_ms = Some(until);
        presence_result(Some(until))
    }

    fn presence_auto(&self, body: &str) -> Answer {
        let _: EmptyPresenceRequest = self.document(body)?;
        lock(&self.presence).allow_until_unix_ms = None;
        presence_result(None)
    }

    fn power(&self, body: &str, caller: &PeerNode) -> Answer {
        let document: PowerRequest = self.document(body)?;
        if document.schema != POWER_REQUEST_SCHEMA {
            return Err(schema_mismatch(POWER_REQUEST_SCHEMA, &document.schema));
        }
        // A run in progress must not be cut off by a power action. Refuse rather
        // than count down: the operator cancels the run or waits for it.
        if self.runs.active_runs() > 0 {
            return Err((
                409,
                failure(
                    "run_active",
                    "a remote run is active on this machine; cancel it or wait for it to finish",
                ),
            ));
        }
        match self.controller.request(document.action, document.delay_s) {
            Ok(pending) => {
                self.runs.release_linger_for_power_action();
                eprintln!(
                    "barged: {} accepted from {} ({}), fires at {}",
                    pending.action.as_str(),
                    caller.name,
                    caller.stable_id,
                    pending.deadline_unix_ms
                );
                Ok((
                    202,
                    encode(&PowerResult::new(pending.action, pending.deadline_unix_ms))?,
                ))
            }
            Err(error @ RequestError::Pending(_)) => {
                Err((409, failure("pending", error.to_string())))
            }
            Err(error @ RequestError::DelayTooLong { .. }) => {
                Err((400, failure("bad_request", error.to_string())))
            }
            Err(error @ RequestError::UnknownAction) => {
                Err((400, failure("bad_request", error.to_string())))
            }
            Err(error @ RequestError::Unsupported) => {
                Err((501, failure("unsupported", error.to_string())))
            }
        }
    }

    fn cancel(&self, body: &str) -> Answer {
        let document: Cancel = self.document(body)?;
        if document.schema != CANCEL_SCHEMA {
            return Err(schema_mismatch(CANCEL_SCHEMA, &document.schema));
        }
        if !self.controller.supported() {
            return Err((
                501,
                failure("unsupported", RequestError::Unsupported.to_string()),
            ));
        }
        let cancelled = self.controller.cancel();
        Ok((200, encode(&CancelResult::new(cancelled))?))
    }

    fn pair_start(&self, body: &str) -> Answer {
        #[derive(serde::Deserialize)]
        struct PairSchema {
            schema: String,
        }
        let header: PairSchema = self.document(body)?;
        let now_ms = self.clock.now_unix_ms();
        match header.schema.as_str() {
            PAIR_COMMIT_SCHEMA => {
                let document: PairCommit = self.document(body)?;
                let response = self
                    .pairing
                    .commit(&document.client_name, &document.commitment, now_ms)
                    .map_err(pair_start_refusal)?;
                Ok((202, encode(&response)?))
            }
            PAIR_REQUEST_SCHEMA if !self.refuse_legacy_pairing => {
                let document: PairRequest = self.document(body)?;
                let (response, code) = self
                    .pairing
                    .start(&document.client_name, &document.public_key, now_ms)
                    .map_err(pair_start_refusal)?;
                self.notify_pair(
                    &response.request_id,
                    document.client_name.trim().to_owned(),
                    code,
                );
                Ok((202, encode(&response)?))
            }
            PAIR_REQUEST_SCHEMA => Err((
                403,
                failure("legacy_pairing_disabled", "use commit-reveal pairing (v2)"),
            )),
            actual => Err(schema_mismatch(PAIR_COMMIT_SCHEMA, actual)),
        }
    }

    fn pair_reveal(&self, request_id: &str, body: &str) -> Answer {
        let document: PairReveal = self.document(body)?;
        if document.schema != PAIR_REVEAL_SCHEMA {
            return Err(schema_mismatch(PAIR_REVEAL_SCHEMA, &document.schema));
        }
        let (client_name, code) = self
            .pairing
            .reveal(request_id, &document.public_key, self.clock.now_unix_ms())
            .map_err(decision_refusal)?;
        self.notify_pair(request_id, client_name, code);
        self.pair_status(request_id)
    }

    fn notify_pair(&self, request_id: &str, client_name: String, code: String) {
        let notice = PairNotification {
            request_id: request_id.to_owned(),
            client_name,
            code,
        };
        let pairing = Arc::clone(&self.pairing);
        let state = Arc::clone(&self.state);
        let clock = Arc::clone(&self.clock);
        let callback = Arc::new(move |request_id: &str, action: PairAction| {
            let now = clock.now_unix_ms();
            match action {
                PairAction::Approve => {
                    if let Err(err) = pairing.approve(request_id, &state, now) {
                        eprintln!("barged: notification approve failed: {err:?}");
                    }
                }
                PairAction::Deny => {
                    if let Err(err) = pairing.deny(request_id, now) {
                        eprintln!("barged: notification deny failed: {err:?}");
                    }
                }
            }
        });
        self.notifier.notify(notice, callback);
    }

    fn pair_status(&self, request_id: &str) -> Answer {
        let now_ms = self.clock.now_unix_ms();
        let status = self
            .pairing
            .status(request_id, now_ms)
            .ok_or_else(|| (404, failure("not_found", "unknown pairing request")))?;
        Ok((200, encode(&status)?))
    }

    fn pair_pending(&self) -> Answer {
        let now_ms = self.clock.now_unix_ms();
        let requests = self.pairing.pending(now_ms);
        Ok((200, encode(&barge_machine::PendingPairList::new(requests))?))
    }

    fn pair_approve(&self, request_id: &str, body: &str) -> Answer {
        self.check_optional_decision_body(body)?;
        let now_ms = self.clock.now_unix_ms();
        let client = self
            .pairing
            .approve(request_id, &self.state, now_ms)
            .map_err(decision_refusal)?;
        Ok((200, encode(&PairApproved::new(request_id, client))?))
    }

    fn pair_deny(&self, request_id: &str, body: &str) -> Answer {
        self.check_optional_decision_body(body)?;
        let now_ms = self.clock.now_unix_ms();
        self.pairing
            .deny(request_id, now_ms)
            .map_err(decision_refusal)?;
        Ok((200, encode(&PairDenied::new(request_id))?))
    }

    fn check_optional_decision_body(&self, body: &str) -> std::result::Result<(), Refusal> {
        if body.trim().is_empty() {
            return Ok(());
        }
        let document: PairDecision = self.document(body)?;
        if document.schema != PAIR_DECISION_SCHEMA {
            return Err(schema_mismatch(PAIR_DECISION_SCHEMA, &document.schema));
        }
        Ok(())
    }

    fn list_clients(&self) -> Answer {
        let clients = self
            .state
            .list_clients()
            .map_err(|e| (500, failure("internal", e.to_string())))?
            .into_iter()
            .map(|c| c.summary())
            .collect();
        Ok((200, encode(&ClientList::new(clients))?))
    }

    fn revoke_client(&self, client_id: &str) -> Answer {
        let removed = self
            .state
            .remove_client(client_id)
            .map_err(|e| (500, failure("internal", e.to_string())))?;
        if !removed {
            return Err((
                404,
                failure("not_found", format!("client {client_id:?} is not paired")),
            ));
        }
        Ok((200, encode(&ClientRevoked::new(client_id))?))
    }

    fn runs_start(&self, body: &str) -> Answer {
        let document: RunStartRequest = self.document(body)?;
        if document.schema != RUN_START_REQUEST_SCHEMA {
            return Err(schema_mismatch(RUN_START_REQUEST_SCHEMA, &document.schema));
        }
        let response = self.admit(|| self.runs.start(document).map_err(run_refusal))?;
        Ok((202, encode(&response)?))
    }

    /// Admit work against the idle hand-back: the power countdown is checked
    /// and the work registered under one lock, so the hand-back cannot sleep
    /// the machine under a run admitted after it read the registry.
    ///
    /// New work takes the machine back from the idle hand-back: its countdown
    /// is withdrawn and the run is admitted. A caller's explicit countdown is
    /// not ours to withdraw, so that is still refused.
    fn admit<T>(
        &self,
        admit: impl FnOnce() -> std::result::Result<T, Refusal>,
    ) -> std::result::Result<T, Refusal> {
        let _gate = lock(&self.admission);
        if self.controller.cancel_handback() {
            eprintln!("barged: new work withdrew the idle-suspend hand-back");
        }
        self.require_no_power_countdown()?;
        admit()
    }

    fn require_no_power_countdown(&self) -> std::result::Result<(), Refusal> {
        // A countdown still running would sleep the machine under the run. That
        // includes one whose power call is in flight: it stays pending until the
        // call returns.
        if let Some(pending) = self.controller.pending() {
            return Err((
                409,
                failure(
                    "power_pending",
                    format!(
                        "a {} is counting down until {}; cancel it or try again after it",
                        pending.action.as_str(),
                        pending.deadline_unix_ms
                    ),
                ),
            ));
        }
        Ok(())
    }

    fn runs_cancel(&self, request_id: &str, body: &str) -> Answer {
        if !body.trim().is_empty() {
            let document: RunCancelRequest = self.document(body)?;
            if document.schema != RUN_CANCEL_REQUEST_SCHEMA {
                return Err(schema_mismatch(RUN_CANCEL_REQUEST_SCHEMA, &document.schema));
            }
        }
        let response = self.runs.cancel(request_id).map_err(run_refusal)?;
        Ok((200, encode(&response)?))
    }

    fn runs_git_credential(&self, request_id: &str, body: &str) -> Answer {
        let document: RunGitCredentialRequest = self.document(body)?;
        if document.schema != RUN_GIT_CREDENTIAL_REQUEST_SCHEMA {
            return Err(schema_mismatch(
                RUN_GIT_CREDENTIAL_REQUEST_SCHEMA,
                &document.schema,
            ));
        }
        let response = self
            .runs
            .answer_git_credential(request_id, &document)
            .map_err(run_refusal)?;
        Ok((200, encode(&response)?))
    }

    fn runs_result(&self, request_id: &str) -> Answer {
        let response = self.runs.result(request_id).map_err(run_refusal)?;
        Ok((200, encode(&response)?))
    }

    fn runs_fetch_log(&self, request_id: &str) -> Answer {
        let response = self.runs.fetch_log(request_id).map_err(run_refusal)?;
        Ok((200, encode(&response)?))
    }

    fn runs_fetch_output(&self, request_id: &str, index: &str) -> RouteOutcome {
        let not_found = || {
            (
                404,
                failure(
                    "not_found",
                    format!("no output {index:?} for run {request_id:?}"),
                ),
            )
        };
        let index: usize = index.parse().map_err(|_| not_found())?;
        let output = self
            .runs
            .fetch_output(request_id, index)
            .map_err(run_refusal)?;
        Ok(Handled::File(output))
    }

    fn document<T: serde::de::DeserializeOwned>(
        &self,
        body: &str,
    ) -> std::result::Result<T, Refusal> {
        if body.trim().is_empty() {
            return Err((
                400,
                failure("bad_request", "the request body must be a JSON document"),
            ));
        }
        serde_json::from_str(body).map_err(|error| {
            (
                400,
                failure(
                    "bad_request",
                    format!("the request body is not a valid document: {error}"),
                ),
            )
        })
    }
}

/// Pairing and client management are a LAN act: physical presence at the LAN
/// address is what counts. The tailnet listener refuses them outright.
fn require_lan_surface(surface: Surface) -> std::result::Result<(), Refusal> {
    match surface {
        Surface::Lan => Ok(()),
        Surface::Tailnet => Err((
            400,
            failure(
                "bad_request",
                "pairing and client management are served only on the LAN address",
            ),
        )),
    }
}

/// Lock a side the daemon owns. A panic elsewhere cannot leave the side in a
/// state this code cannot use, so a poisoned lock is read through.
fn lock<T>(side: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    side.lock().unwrap_or_else(PoisonError::into_inner)
}

fn handle_runs_have(runs: &RunManager, body: &str, advertise_seed: bool) -> Answer {
    let document: RunHaveRequest = parse_document(body)?;
    if document.schema != RUN_HAVE_REQUEST_SCHEMA {
        return Err(schema_mismatch(RUN_HAVE_REQUEST_SCHEMA, &document.schema));
    }
    let mut response = runs.have(&document).map_err(run_refusal)?;
    if !advertise_seed {
        response.max_seed_bytes = None;
    }
    Ok((200, encode(&response)?))
}

fn handle_runs_upload(runs: &RunManager, body: &str) -> Answer {
    let document: RunUploadRequest = parse_document(body)?;
    if document.schema != RUN_UPLOAD_REQUEST_SCHEMA {
        return Err(schema_mismatch(RUN_UPLOAD_REQUEST_SCHEMA, &document.schema));
    }
    let response = runs.upload(&document).map_err(run_refusal)?;
    Ok((200, encode(&response)?))
}

fn handle_binary_upload(
    runs: &RunManager,
    auth: &AuthContext,
    head: &RequestHead,
    stream: &mut TcpStream,
    (peer, surface): (SocketAddr, Surface),
    response_mac: &mut Option<auth::ResponseMac>,
) -> Answer {
    let sha256 = find_header(&head.headers, source_upload::SHA256_HEADER)
        .filter(|digest| auth::decode(digest, 32).is_some())
        .ok_or_else(|| {
            (
                400,
                failure("bad_request", "missing or invalid source upload digest"),
            )
        })?;
    // Check the MAC and consume the nonce before streaming. The receiver
    // verifies the signed digest against the body before applying anything.
    auth.authorize_caller_digest(
        &head.method,
        &head.url,
        &head.headers,
        sha256,
        Some(peer),
        surface,
    )?
    .authenticate_response(response_mac);
    let deadline = Instant::now() + SOURCE_UPLOAD_READ_TIMEOUT;
    let mut body = RequestBody::new(stream, head, deadline);
    let response = runs
        .upload_source(&mut body, head.content_length as u64, sha256)
        .map_err(run_refusal)?;
    Ok((200, encode(&response)?))
}

fn parse_document<T: serde::de::DeserializeOwned>(body: &str) -> std::result::Result<T, Refusal> {
    if body.trim().is_empty() {
        return Err((
            400,
            failure("bad_request", "the request body must be a JSON document"),
        ));
    }
    serde_json::from_str(body).map_err(|error| {
        (
            400,
            failure(
                "bad_request",
                format!("the request body is not a valid document: {error}"),
            ),
        )
    })
}

fn write_json_response(stream: &mut impl Write, status: u16, body: &str) {
    write_authenticated_json(stream, status, body, None);
}

fn write_authenticated_json(
    stream: &mut impl Write,
    status: u16,
    body: &str,
    mac: Option<&auth::ResponseMac>,
) {
    let response = authenticated_json_response(status, body, mac);
    if let Err(error) = stream.write_all(response.as_bytes()) {
        eprintln!("barged: cannot answer the client: {error}");
    }
}

fn authenticated_json_response(status: u16, body: &str, mac: Option<&auth::ResponseMac>) -> String {
    let signature = response_signature_header(mac, status, "json/15", body.as_bytes());
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{RUN_KEEPALIVE_HEADER}: 15\r\n{signature}Connection: close\r\n\r\n{body}",
        reason(status),
        body.len()
    )
}

fn response_signature_header(
    mac: Option<&auth::ResponseMac>,
    status: u16,
    kind: &str,
    body: &[u8],
) -> String {
    mac.and_then(|mac| mac.sign(status, kind, body))
        .map_or_else(String::new, |tag| {
            format!("{}: {tag}\r\n", auth::RESPONSE_SIGNATURE)
        })
}

fn run_refusal(error: RunError) -> Refusal {
    match error {
        RunError::Disabled => (
            403,
            failure(
                "runs_disabled",
                "remote runs are disabled in barged configuration",
            ),
        ),
        RunError::BadRequest(message) => (400, failure("bad_request", message)),
        RunError::TooLarge(message) => (413, failure("too_large", message)),
        RunError::NotFound(message) => (404, failure("not_found", message)),
        RunError::Conflict { code, message } => (409, failure(code, message)),
        RunError::Internal(message) => (500, failure("internal", message)),
    }
}

fn stream_run_response(
    mut stream: TcpStream,
    runs: Arc<RunManager>,
    request_id: String,
    attach: StreamAttach,
    response_mac: Option<auth::ResponseMac>,
) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let signature = response_signature_header(response_mac.as_ref(), 200, "run-stream", b"");
    let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n{signature}Connection: close\r\n\r\n");
    if stream.write_all(header.as_bytes()).is_err() {
        if let StreamAttach::Live(guard) = attach {
            guard.handle().disconnect();
        }
        return;
    }

    match attach {
        StreamAttach::Finished(result) => {
            let mut seq = 1u64;
            let now = runs.now_unix_ms();
            if let Ok(log) = runs.fetch_log(&request_id) {
                if let Some(raw) = base64::decode(&log.content_base64) {
                    for chunk in raw.chunks(REPLAY_CHUNK_BYTES) {
                        let event = RunStreamEvent::new(
                            seq,
                            now,
                            RunStreamEventKind::Output {
                                stream: RunOutputStream::Stdout,
                                data_base64: base64::encode(chunk),
                            },
                        );
                        if !write_stream_event(&mut stream, &event, response_mac.as_ref()) {
                            return;
                        }
                        seq += 1;
                    }
                }
            }
            let finished = RunStreamEvent::new(
                seq,
                result.finished_ms,
                RunStreamEventKind::Finished { result },
            );
            if write_stream_event(&mut stream, &finished, response_mac.as_ref()) {
                let _ = stream.write_all(b"0\r\n\r\n");
                let _ = stream.flush();
            }
        }
        StreamAttach::Live(guard) => {
            let handle = guard.handle();
            let mut cursor = 0usize;
            let mut seq = 0u64;
            let mut last_sent = Instant::now();
            loop {
                let (events, next, finished) = handle.read_events_from(cursor, STREAM_POLL);
                for mut event in events {
                    seq += 1;
                    event.seq = seq;
                    if !write_stream_event(&mut stream, &event, response_mac.as_ref()) {
                        if !handle.is_finished() {
                            handle.disconnect();
                        }
                        return;
                    }
                    last_sent = Instant::now();
                }
                cursor = next;
                if finished {
                    let _ = stream.write_all(b"0\r\n\r\n");
                    let _ = stream.flush();
                    return;
                }
                if last_sent.elapsed() >= STREAM_KEEPALIVE {
                    seq += 1;
                    let keepalive = RunStreamEvent::new(
                        seq,
                        runs.now_unix_ms(),
                        RunStreamEventKind::Stage {
                            stage: barge::run::RunStage::Syncing,
                        },
                    );
                    if !write_stream_event(&mut stream, &keepalive, response_mac.as_ref()) {
                        handle.disconnect();
                        return;
                    }
                    last_sent = Instant::now();
                }
                if peer_disconnected(&stream) {
                    handle.disconnect();
                    return;
                }
            }
        }
    }
}

/// Sends a retained output as a fixed-length body, with its recorded digest.
fn stream_output_response(
    mut stream: TcpStream,
    output: RetainedOutput,
    mac: Option<auth::ResponseMac>,
) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let metadata = format!("{}\n{}", output.bytes, output.sha256);
    let signature = response_signature_header(mac.as_ref(), 200, "run-output", metadata.as_bytes());
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n{RUN_OUTPUT_SHA256_HEADER}: {}\r\n{signature}Connection: close\r\n\r\n",
        output.bytes, output.sha256
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut file = output.file;
    let _ = std::io::copy(&mut (&mut file).take(output.bytes), &mut stream);
    let _ = stream.flush();
}

fn write_stream_event(
    stream: &mut TcpStream,
    event: &RunStreamEvent,
    mac: Option<&auth::ResponseMac>,
) -> bool {
    let Ok(mut line) = serde_json::to_string(event) else {
        return false;
    };
    if let Some(tag) = mac.and_then(|mac| mac.sign(200, "run-event", line.as_bytes())) {
        line.pop(); // The serialized event is a JSON object.
        line.push_str(&format!(r#","response_mac":"{tag}"}}"#));
    }
    line.push('\n');
    let chunk = format!("{:x}\r\n{line}\r\n", line.len());
    stream.write_all(chunk.as_bytes()).is_ok() && stream.flush().is_ok()
}

fn peer_disconnected(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let mut byte = [0_u8; 1];
    let disconnected = match stream.peek(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(_) => true,
    };
    let _ = stream.set_nonblocking(false);
    disconnected
}

fn pair_start_refusal(error: PairStartError) -> Refusal {
    match error {
        PairStartError::InvalidInput(msg) => (400, failure("bad_request", msg)),
        PairStartError::TooManyPending => (
            409,
            failure("too_many_pending", "too many pending pairing requests"),
        ),
        PairStartError::Internal(msg) => (500, failure("internal", msg)),
    }
}

fn decision_refusal(error: PairDecisionError) -> Refusal {
    match error {
        PairDecisionError::AwaitingReveal => (
            409,
            failure("awaiting_reveal", "client has not revealed its pairing key"),
        ),
        PairDecisionError::InvalidReveal => (
            400,
            failure(
                "invalid_reveal",
                "pairing key reveal does not match a pending commitment",
            ),
        ),
        PairDecisionError::NotFound => (404, failure("not_found", "unknown pairing request")),
        PairDecisionError::AlreadyDecided(PairStatus::Approved) => (
            409,
            failure("already_decided", "pairing request was already approved"),
        ),
        PairDecisionError::AlreadyDecided(_) => (
            409,
            failure("already_decided", "pairing request was already denied"),
        ),
        PairDecisionError::Expired => (409, failure("expired", "pairing request has expired")),
        PairDecisionError::Internal(msg) => (500, failure("internal", msg)),
    }
}

fn method_not_allowed(path: String, method: &str) -> Refusal {
    (
        405,
        failure(
            "method_not_allowed",
            format!("{path} does not accept {method}"),
        ),
    )
}

fn valid_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn headers_have_auth(headers: &[(String, String)]) -> bool {
    find_header(headers, auth::SIGNATURE).is_some()
        || find_header(headers, auth::TIMESTAMP).is_some()
        || find_header(headers, auth::NONCE).is_some()
        || find_header(headers, auth::CLIENT_ID).is_some()
}

#[cfg(target_os = "linux")]
fn default_notifier() -> Arc<dyn PairingNotifier> {
    Arc::new(crate::notify::DesktopNotifier)
}

#[cfg(not(target_os = "linux"))]
fn default_notifier() -> Arc<dyn PairingNotifier> {
    Arc::new(crate::notify::NoopNotifier)
}

#[cfg(target_os = "linux")]
fn default_advertiser() -> Arc<dyn MdnsAdvertiser> {
    Arc::new(crate::mdns::AvahiAdvertiser)
}

#[cfg(not(target_os = "linux"))]
fn default_advertiser() -> Arc<dyn MdnsAdvertiser> {
    Arc::new(crate::mdns::UnavailableMdns)
}

struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: String,
}

struct RequestHead {
    version: Option<u8>,
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    content_length: usize,
    buffered: Vec<u8>,
    header_end: usize,
    deadline: Instant,
}

fn read_request_head(stream: &mut impl Connection) -> std::result::Result<RequestHead, Refusal> {
    let bad = || {
        (
            400,
            failure("bad_request", "invalid or incomplete HTTP request"),
        )
    };
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let header_end = loop {
        if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break index + 4;
        }
        if bytes.len() >= MAX_HEADERS {
            return Err(bad());
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(bad)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| bad())?;
        let n = stream.read(&mut chunk).map_err(|_| bad())?;
        if n == 0 {
            return Err(bad());
        }
        bytes.extend_from_slice(&chunk[..n]);
    };
    if header_end > MAX_HEADERS {
        return Err(bad());
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut headers);
    if !matches!(
        parsed.parse(&bytes[..header_end]),
        Ok(httparse::Status::Complete(_))
    ) {
        return Err(bad());
    }
    let method = parsed.method.ok_or_else(bad)?.to_string();
    let url = parsed.path.ok_or_else(bad)?.to_string();
    let headers: Vec<(String, String)> = parsed
        .headers
        .iter()
        .map(|h| {
            std::str::from_utf8(h.value)
                .map(|v| (h.name.to_string(), v.to_string()))
                .map_err(|_| bad())
        })
        .collect::<std::result::Result<_, _>>()?;
    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(bad());
    }
    let lengths: Vec<_> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .collect();
    if lengths.len() > 1 {
        return Err(bad());
    }
    let content_length = match lengths.first() {
        Some((_, v)) => v.trim().parse::<usize>().map_err(|_| bad())?,
        None => 0,
    };
    Ok(RequestHead {
        version: parsed.version,
        method,
        url,
        headers,
        content_length,
        buffered: bytes,
        header_end,
        deadline,
    })
}

/// Reads exactly the declared body length, including bytes prefetched with
/// the headers. A single deadline covers the whole body regardless of progress.
struct RequestBody<'a, S> {
    stream: &'a mut S,
    buffered: &'a [u8],
    remaining: usize,
    deadline: Instant,
}

impl<'a, S: Connection> RequestBody<'a, S> {
    fn new(stream: &'a mut S, head: &'a RequestHead, deadline: Instant) -> Self {
        Self {
            stream,
            buffered: &head.buffered[head.header_end..],
            remaining: head.content_length,
            deadline,
        }
    }
}

impl<S: Connection> Read for RequestBody<'_, S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer.len().min(self.remaining);
        if limit == 0 {
            return Ok(0);
        }
        let count = if self.buffered.is_empty() {
            let timeout = self
                .deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "HTTP body deadline expired")
                })?;
            self.stream.set_read_timeout(Some(timeout))?;
            let count = self.stream.read(&mut buffer[..limit])?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete HTTP body",
                ));
            }
            count
        } else {
            self.buffered.read(&mut buffer[..limit])?
        };
        self.remaining -= count;
        Ok(count)
    }
}

fn read_request_body(
    stream: &mut impl Connection,
    head: RequestHead,
    max_body: u64,
    body_deadline: Instant,
) -> std::result::Result<Request, Refusal> {
    let bad = || {
        (
            400,
            failure("bad_request", "invalid or incomplete HTTP request"),
        )
    };
    if head.content_length as u64 > max_body {
        return Err((
            413,
            failure(
                "too_large",
                format!("the request body is larger than {max_body} bytes"),
            ),
        ));
    }
    let mut bytes = Vec::new();
    RequestBody::new(stream, &head, body_deadline)
        .read_to_end(&mut bytes)
        .map_err(|_| bad())?;
    let body = String::from_utf8(bytes).map_err(|_| bad())?;
    Ok(Request {
        method: head.method,
        url: head.url,
        headers: head.headers,
        body,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn schema_mismatch(expected: &str, actual: &str) -> Refusal {
    (
        400,
        failure(
            "bad_request",
            format!("expected schema {expected}, not {actual:?}"),
        ),
    )
}

fn presence_result(until_unix_ms: Option<u64>) -> Answer {
    Ok((
        200,
        encode(&PresenceResult {
            schema: PRESENCE_RESULT_SCHEMA.to_string(),
            until_unix_ms,
        })?,
    ))
}

fn encode<T: serde::Serialize>(document: &T) -> std::result::Result<String, Refusal> {
    serde_json::to_string(document).map_err(|error| {
        (
            500,
            failure("internal", format!("cannot encode a response: {error}")),
        )
    })
}

/// An error document. The literal fallback keeps a refused response a document
/// with a schema even if encoding fails.
fn failure(kind: &str, message: impl Into<String>) -> String {
    serde_json::to_string(&DaemonError::new(kind, message)).unwrap_or_else(|_| {
        String::from(
            r#"{"schema":"barge.daemon-error/1","error":"internal","message":"cannot encode the error"}"#,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PeerError, Result as DaemonResult};

    #[derive(Debug)]
    pub(super) struct FixedLookup(pub(super) Option<PeerNode>);

    impl PeerLookup for FixedLookup {
        fn identify(&self, _peer: SocketAddr) -> std::result::Result<PeerNode, PeerError> {
            self.0
                .clone()
                .ok_or_else(|| PeerError::new("no tailnet identity for this peer"))
        }
    }

    #[derive(Debug)]
    pub(super) struct NoPower;

    impl crate::PowerBackend for NoPower {
        fn perform(
            &self,
            action: barge_machine::PowerActionKind,
        ) -> DaemonResult<Box<dyn crate::PowerTransition>> {
            Err(Error::new(format!(
                "no power in this test ({})",
                action.as_str()
            )))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> DaemonResult<crate::IdleInhibitor> {
            Err(Error::new("no sleep lock in this test"))
        }
    }

    fn tailscale_config(temp: &barge::testing::TempDir) -> Config {
        Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","allowed_nodes":["mac"],"state_dir":{}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap()
    }

    pub(super) fn lan_config(temp: &barge::testing::TempDir) -> Config {
        Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap()
    }

    fn run_start_body(request_id: &str) -> String {
        serde_json::json!({
            "schema": barge_machine::RUN_START_REQUEST_SCHEMA,
            "request_id": request_id,
            "repo": "https://example.invalid/r.git",
            "base": "a".repeat(40),
            "expected_tree": "b".repeat(40),
            "command": ["true"],
            "budget_ms": 1000,
            "slot": 0,
            "owner": {"worktree": "lease-1"},
            "version": 2,
        })
        .to_string()
    }

    fn service_start_body(request_id: &str) -> String {
        let run: serde_json::Value =
            serde_json::from_str(&run_start_body(request_id)).expect("valid run document");
        serde_json::json!({
            "schema": barge_machine::SERVICE_START_SCHEMA,
            "run": run,
            "ttl_s": 60,
            "ports": [{"name": "http", "port": 8080}],
        })
        .to_string()
    }

    #[test]
    fn new_work_withdraws_a_hand_back_countdown_but_not_a_caller_countdown() {
        use barge_machine::PowerActionKind;

        let temp = barge::testing::TempDir::new("admit-handback").unwrap();
        let clock = Arc::new(crate::SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let daemon = Daemon::new(
            &tailscale_config(&temp),
            controller.clone(),
            Arc::new(FixedLookup(None)),
            clock,
        )
        .unwrap();

        // Both run and service starts admit through this gate.
        assert!(daemon.admit(|| Ok::<_, Refusal>(())).is_ok());

        // The idle hand-back's countdown yields to new work: the request gets
        // past admission and is refused only because runs are disabled here.
        controller
            .request_handback(PowerActionKind::Sleep, 30, Arc::new(|| Ok(())))
            .unwrap();
        let (status, refusal) = daemon
            .runs_start(&run_start_body("run-handback"))
            .unwrap_err();
        assert_eq!(status, 403);
        assert!(refusal.contains("runs_disabled"), "{refusal}");
        assert_eq!(controller.pending(), None);

        // A caller's explicit countdown is not ours to withdraw.
        controller.request(PowerActionKind::Restart, 30).unwrap();
        let (status, refusal) = daemon
            .runs_start(&run_start_body("run-caller"))
            .unwrap_err();
        assert_eq!(status, 409);
        assert!(refusal.contains("power_pending"), "{refusal}");
        assert!(controller.pending().is_some());
        assert!(controller.cancel());
    }

    #[test]
    fn a_service_start_also_withdraws_a_hand_back_countdown() {
        use barge_machine::PowerActionKind;

        let temp = barge::testing::TempDir::new("admit-service-handback").unwrap();
        let config = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","allowed_nodes":["mac"],"state_dir":{},"runs":{{"enabled":true,"mode":"managed","volume":"Builds"}}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        let clock = Arc::new(crate::SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let daemon = Daemon::new(
            &config,
            controller.clone(),
            Arc::new(FixedLookup(None)),
            clock,
        )
        .unwrap();
        let start = || match daemon.dispatch_services(
            "POST",
            "/v1/services/start",
            &service_start_body("service-handback"),
        ) {
            Some(Err(refusal)) => refusal,
            Some(Ok(_)) => panic!("this machine has no run image, so the start is refused"),
            None => panic!("the service route handles this path"),
        };

        // The hand-back's countdown yields to a service start: admission passes
        // and the refusal is about the missing image, not the countdown.
        controller
            .request_handback(PowerActionKind::Sleep, 30, Arc::new(|| Ok(())))
            .unwrap();
        let (status, refusal) = start();
        assert_eq!(status, 409);
        assert!(refusal.contains("\"refused\""), "{refusal}");
        assert!(!refusal.contains("power_pending"), "{refusal}");
        assert_eq!(controller.pending(), None);

        // A caller's countdown still refuses the service.
        controller.request(PowerActionKind::Restart, 30).unwrap();
        let (status, refusal) = start();
        assert_eq!(status, 409);
        assert!(refusal.contains("power_pending"), "{refusal}");
    }

    #[test]
    fn presence_holds_refresh_expire_and_remain_independent() {
        #[derive(Default)]
        struct FakeClock(std::sync::atomic::AtomicU64);
        impl Clock for FakeClock {
            fn now_unix_ms(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        let temp = barge::testing::TempDir::new("presence-hold").unwrap();
        let clock = Arc::new(FakeClock::default());
        let daemon = Daemon::new(
            &tailscale_config(&temp),
            PowerController::new(Arc::new(NoPower), clock.clone()),
            Arc::new(FixedLookup(None)),
            clock.clone(),
        )
        .unwrap();
        let first = PeerNode::new("one", "deck");
        let second = PeerNode::new("two", "phone");
        for ttl in [29, 901] {
            assert_eq!(
                daemon
                    .presence_hold(&format!(r#"{{"ttl_s":{ttl},"reason":"game"}}"#), &first)
                    .unwrap_err()
                    .0,
                400
            );
        }
        let unauthorized = Request {
            method: "POST".into(),
            url: "/v1/presence/hold".into(),
            headers: vec![],
            body: r#"{"ttl_s":30,"reason":"game"}"#.into(),
        };
        assert!(matches!(
            daemon.route(
                &unauthorized,
                Some("127.0.0.1:1234".parse().unwrap()),
                Surface::Tailnet
            ),
            Err((401 | 403, _))
        ));
        daemon
            .presence_hold(r#"{"ttl_s":30,"reason":"game"}"#, &first)
            .unwrap();
        let read = || -> serde_json::Value {
            serde_json::from_str(
                &daemon
                    .state_answer(true, false, false, false, false, None)
                    .unwrap()
                    .1,
            )
            .unwrap()
        };
        let state = read();
        assert_eq!(state["load"]["user_active"], true);
        assert_eq!(state["load"]["user_active_via"], "hold");
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum OldSource {
            IdleMonitor,
            ResumeGrace,
            Logind,
            Unknown,
        }
        #[derive(serde::Deserialize)]
        struct OldLoad {
            user_active: bool,
            user_active_source: OldSource,
        }
        let old: OldLoad = serde_json::from_value(state["load"].clone()).unwrap();
        assert!(old.user_active && matches!(old.user_active_source, OldSource::IdleMonitor));
        clock.0.store(10_000, Ordering::SeqCst);
        daemon
            .presence_hold(r#"{"ttl_s":30,"reason":"refreshed"}"#, &first)
            .unwrap();
        daemon
            .presence_hold(r#"{"ttl_s":60,"reason":"other"}"#, &second)
            .unwrap();
        assert_eq!(read()["load"]["presence_hold"]["client"], "phone");
        daemon.presence_release("{}", &second).unwrap();
        assert_eq!(read()["load"]["presence_hold"]["reason"], "refreshed");
        clock.0.store(30_000, Ordering::SeqCst);
        assert_eq!(read()["load"]["user_active_via"], "hold");
        clock.0.store(40_000, Ordering::SeqCst);
        assert!(read()["load"].get("presence_hold").is_none());
        daemon
            .presence_hold(r#"{"ttl_s":30,"reason":"again"}"#, &first)
            .unwrap();
        daemon.presence_release("{}", &first).unwrap();
        assert!(read()["load"].get("presence_hold").is_none());
    }

    #[test]
    fn runs_are_given_the_paths_the_daemon_keeps_private() {
        let temp = barge::testing::TempDir::new("barged-private-wiring").unwrap();
        let config = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{},"control":{{"socket":{}}}}}"#,
                serde_json::to_string(&temp.child("state")).unwrap(),
                serde_json::to_string(&temp.child("sockets/c.sock")).unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        let clock = Arc::new(crate::SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let peers = Arc::new(FixedLookup(None));
        let daemon = Daemon::new(&config, controller, peers, clock).unwrap();
        let mount = |dir: &str| {
            let source = temp.child(dir);
            daemon
                .runs
                .private_paths()
                .check(&[barge_containers::BindMount {
                    target: source.clone(),
                    source,
                    read_only: true,
                }])
        };
        assert!(mount("sockets").is_err());
        assert!(mount("state").is_err());
        assert!(mount("tools").is_ok());
    }

    #[test]
    fn machine_state_only_reports_run_metadata_on_opt_in() {
        let temp = barge::testing::TempDir::new("barged-run-state").unwrap();
        let mut config = tailscale_config(&temp);
        config.labels = vec!["Xcode".into(), "fast".into()];
        let clock = Arc::new(crate::SystemClock);
        #[cfg(not(target_os = "linux"))]
        let power = crate::Unavailable;
        #[cfg(target_os = "linux")]
        let power = NoPower;
        let daemon = Daemon::new(
            &config,
            PowerController::new(Arc::new(power), clock.clone()),
            Arc::new(FixedLookup(Some(PeerNode::new("id", "mac")))),
            clock.clone(),
        )
        .unwrap()
        .with_runs(Arc::new(
            RunManager::new(
                &crate::RunsConfig {
                    enabled: true,
                    mode: Some(barge::run::RunMode::Managed),
                    mounts: vec![barge_machine::RunMount {
                        path: "/opt/tools".into(),
                        writable: false,
                    }],
                    ..Default::default()
                },
                "test".into(),
                clock,
            )
            .with_labels(config.labels.clone()),
        ));
        let get_state = |url: &str| {
            daemon
                .route(
                    &Request {
                        method: "GET".into(),
                        url: url.into(),
                        headers: Vec::new(),
                        body: String::new(),
                    },
                    Some("127.0.0.1:12345".parse().unwrap()),
                    Surface::Tailnet,
                )
                .unwrap()
                .1
        };
        let ordinary = get_state("/v1/state?load=1");
        let ordinary: serde_json::Value = serde_json::from_str(&ordinary).unwrap();
        for field in [
            "mode",
            "labels",
            "power_supported",
            "active_runs",
            "run_mounts",
            "run_capabilities",
        ] {
            assert!(ordinary.get(field).is_none(), "{ordinary}");
        }
        let detailed = get_state("/v1/state?runs=1");
        let detailed: State = serde_json::from_str(&detailed).unwrap();
        assert_eq!(detailed.mode, Some(barge::run::RunMode::Managed));
        assert_eq!(detailed.labels, config.labels);
        assert!(
            detailed
                .run_capabilities
                .iter()
                .any(|cap| cap == "submodules"),
            "{detailed:?}"
        );
        assert_eq!(
            detailed.run_mounts,
            vec![barge_machine::RunMount {
                path: "/opt/tools".into(),
                writable: false
            }]
        );
        assert_eq!(detailed.power_supported, Some(cfg!(target_os = "linux")));
        assert_eq!(detailed.active_runs, Some(0));
    }

    #[test]
    fn slow_drip_cannot_prevent_cancel() {
        let temp = barge::testing::TempDir::new("barged-drip").unwrap();
        let config = tailscale_config(&temp);
        let controller = PowerController::new(Arc::new(NoPower), Arc::new(crate::SystemClock));
        controller
            .request(barge_machine::PowerActionKind::Shutdown, 60)
            .unwrap();
        let daemon = Arc::new(
            Daemon::new(
                &config,
                controller,
                Arc::new(FixedLookup(Some(PeerNode::new("id", "mac")))),
                Arc::new(crate::SystemClock),
            )
            .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted, ready) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let (stream, peer) = listener.accept().unwrap();
            accepted.send(()).unwrap();
            daemon.handle(stream, peer, Surface::Tailnet, runtime.handle());
            let (stream, peer) = listener.accept().unwrap();
            daemon.handle(stream, peer, Surface::Tailnet, runtime.handle());
        });
        let mut slow = TcpStream::connect(address).unwrap();
        slow.write_all(
            b"POST /v1/power HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n{",
        )
        .unwrap();
        ready.recv().unwrap();
        let (stop_drip, stopped) = std::sync::mpsc::channel();
        let drip = std::thread::spawn(move || {
            while stopped.recv_timeout(Duration::from_millis(500)).is_err() {
                // Keep the connection open even if the server has timed it out.
                let _ = slow.write_all(b" ");
            }
        });
        let start = Instant::now();
        let result = barge_machine::DaemonClient::at(format!("http://{address}")).cancel();
        let elapsed = start.elapsed();
        stop_drip.send(()).unwrap();
        drip.join().unwrap();
        server.join().unwrap();
        assert!(result.unwrap().cancelled);
        assert!(elapsed < Duration::from_secs(5));
    }

    #[test]
    fn an_unidentifiable_caller_is_refused_before_any_endpoint_runs() {
        let temp = barge::testing::TempDir::new("barged-unid").unwrap();
        let config = tailscale_config(&temp);
        let controller = PowerController::new(Arc::new(NoPower), Arc::new(crate::SystemClock));
        let daemon = Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(None)),
            Arc::new(crate::SystemClock),
        )
        .unwrap();
        let refusal = daemon
            .authorize(Some("127.0.0.1:5000".parse().unwrap()))
            .unwrap_err();
        assert_eq!(refusal.0, 403);
        assert!(refusal.1.contains("not_authorized"));
        assert_eq!(
            daemon.authorize(None).unwrap_err().0,
            403,
            "no peer address is a refusal too"
        );
    }

    #[test]
    fn an_identified_node_off_the_allowlist_is_refused() {
        let temp = barge::testing::TempDir::new("barged-allow").unwrap();
        let config = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","allowed_nodes":["mac.tailnet.ts.net"],"state_dir":{}}}"#,
                serde_json::to_string(temp.path()).unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        let controller = PowerController::new(Arc::new(NoPower), Arc::new(crate::SystemClock));
        let daemon = Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(Some(PeerNode::new(
                "n9",
                "intruder.tailnet.ts.net",
            )))),
            Arc::new(crate::SystemClock),
        )
        .unwrap();
        let refusal = daemon
            .authorize(Some("127.0.0.1:5000".parse().unwrap()))
            .unwrap_err();
        assert_eq!(refusal.0, 403);
        assert!(
            refusal.1.contains("is not on the allowlist"),
            "{}",
            refusal.1
        );
    }

    #[test]
    fn v2_pairing_checks_the_reveal_before_approval_and_can_disable_v1() {
        use barge_machine::{KeyPair, PairResponse, PairRole, PAIR_COMMIT_RESPONSE_SCHEMA};

        let temp = barge::testing::TempDir::new("barged-pair-commit").unwrap();
        let clock = Arc::new(crate::SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let mut config = lan_config(&temp);
        assert!(!config.refuse_legacy_pairing);
        config.refuse_legacy_pairing = true;
        let daemon = Daemon::new(&config, controller, Arc::new(FixedLookup(None)), clock).unwrap();
        let post = |path: &str, body: String| {
            daemon.route(
                &Request {
                    method: "POST".to_owned(),
                    url: path.to_owned(),
                    headers: Vec::new(),
                    body,
                },
                None,
                Surface::Lan,
            )
        };
        let client = KeyPair::generate().unwrap();
        let (_, refusal) = post(
            "/v1/pair",
            encode(&PairRequest::new("client", client.public_key_hex())).unwrap(),
        )
        .unwrap_err();
        assert!(refusal.contains("legacy_pairing_disabled"));
        let commit = PairCommit {
            schema: PAIR_COMMIT_SCHEMA.to_owned(),
            client_name: "client".to_owned(),
            commitment: barge_machine::pairing_commitment(&client.public_key_bytes()),
        };
        let (status, body) = post("/v1/pair", encode(&commit).unwrap()).unwrap();
        assert_eq!(status, 202);
        let started: PairResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(started.schema, PAIR_COMMIT_RESPONSE_SCHEMA);
        let id = &started.request_id;
        let reveal = |public_key| {
            post(
                &format!("/v1/pair/{id}/reveal"),
                encode(&PairReveal {
                    schema: PAIR_REVEAL_SCHEMA.to_owned(),
                    public_key,
                })
                .unwrap(),
            )
        };
        assert!(daemon
            .pairing
            .pending(daemon.clock.now_unix_ms())
            .is_empty());
        let (status, _) = reveal(KeyPair::generate().unwrap().public_key_hex()).unwrap_err();
        assert_eq!(status, 400);
        let (status, body) = daemon.pair_approve(id, "").unwrap_err();
        assert_eq!(status, 409);
        assert!(body.contains("awaiting_reveal"));

        reveal(client.public_key_hex()).unwrap();
        let key = barge_machine::parse_public_key(&started.public_key).unwrap();
        let derived = client.derive_v2(&key, PairRole::Client).unwrap();
        let pending = daemon.pairing.pending(daemon.clock.now_unix_ms());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].code, derived.code());
        let paired = daemon
            .pairing
            .approve(id, daemon.state_store(), daemon.clock.now_unix_ms())
            .unwrap();
        let stored = daemon
            .state_store()
            .find_client(&paired.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.key_bytes().as_deref(),
            Some(derived.key().as_slice())
        );
    }

    #[test]
    fn only_a_caller_on_this_machine_learns_where_the_control_socket_is() {
        let temp = barge::testing::TempDir::new("barged-control-location").unwrap();
        let clock = Arc::new(crate::SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let peers = Arc::new(FixedLookup(None));
        let daemon = Daemon::new(&lan_config(&temp), controller, peers, clock).unwrap();
        let request = Request {
            method: "GET".to_string(),
            url: "/v1/control-socket".to_string(),
            headers: Vec::new(),
            body: String::new(),
        };

        let local: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let (status, body) = daemon.route(&request, Some(local), Surface::Lan).unwrap();
        assert_eq!(status, 200);
        let socket = temp.child("control.sock");
        assert!(
            body.contains(&serde_json::to_string(&socket).unwrap()),
            "{body}"
        );

        let remote: SocketAddr = "192.0.2.50:40000".parse().unwrap();
        for peer in [Some(remote), None] {
            let refused = daemon.route(&request, peer, Surface::Lan).unwrap_err();
            assert_eq!(refused.0, 404, "{peer:?}");
            assert!(!refused.1.contains("control.sock"), "{}", refused.1);
        }
    }

    #[test]
    fn approval_routes_refuse_every_unsigned_caller_including_loopback() {
        let temp = barge::testing::TempDir::new("barged-approval-auth").unwrap();
        let config = lan_config(&temp);
        let controller = PowerController::new(Arc::new(NoPower), Arc::new(crate::SystemClock));
        let daemon = Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(None)),
            Arc::new(crate::SystemClock),
        )
        .unwrap();

        let non_localhost: SocketAddr = "192.0.2.50:40000".parse().unwrap();
        let localhost: SocketAddr = "127.0.0.1:40000".parse().unwrap();

        for (method, url) in [
            ("GET", "/v1/pair/pending"),
            ("POST", "/v1/pair/req1/approve"),
            ("POST", "/v1/pair/req1/deny"),
        ] {
            let req = Request {
                method: method.to_string(),
                url: url.to_string(),
                headers: Vec::new(),
                body: String::new(),
            };
            for peer in [Some(non_localhost), Some(localhost), None] {
                let refused = daemon.route(&req, peer, Surface::Lan).unwrap_err();
                assert_eq!(refused.0, 401, "{method} {url} from {peer:?}");
            }
        }

        // And on the other protected routes.
        let state_req = Request {
            method: "GET".to_string(),
            url: "/v1/state".to_string(),
            headers: Vec::new(),
            body: String::new(),
        };
        assert_eq!(
            daemon
                .route(&state_req, Some(localhost), Surface::Lan)
                .unwrap_err()
                .0,
            401
        );
    }

    #[test]
    fn precheck_and_authorize_lan_agree_on_bad_timestamp_and_nonce() {
        let temp = barge::testing::TempDir::new("barged-lan-shared-auth").unwrap();
        let config = lan_config(&temp);
        let clock = Arc::new(crate::SystemClock);
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let daemon = Daemon::new(
            &config,
            controller,
            Arc::new(FixedLookup(None)),
            clock.clone(),
        )
        .unwrap();
        let key = [0xab_u8; 32];
        let client = daemon
            .state_store()
            .add_client("MacBook", &key, clock.now_unix_ms())
            .unwrap();
        let now_s = clock.now_unix_ms() / 1000;
        let auth_ctx = daemon.auth_context();
        let valid_nonce = "11".repeat(16);
        let valid_sig = "22".repeat(32);

        let cases = [
            // Stale timestamp outside 60s window
            (
                (now_s.saturating_sub(120)).to_string(),
                valid_nonce.clone(),
                valid_sig.clone(),
            ),
            // Malformed nonce (wrong length)
            (now_s.to_string(), "abcd".to_string(), valid_sig.clone()),
            // Malformed signature (wrong length)
            (now_s.to_string(), valid_nonce, "deadbeef".to_string()),
        ];

        for (ts, nonce, sig) in cases {
            let headers = vec![
                (auth::CLIENT_ID.to_string(), client.id.clone()),
                (auth::TIMESTAMP.to_string(), ts),
                (auth::NONCE.to_string(), nonce),
                (auth::SIGNATURE.to_string(), sig),
            ];
            let req = Request {
                method: "POST".to_string(),
                url: "/v1/runs/upload".to_string(),
                headers: headers.clone(),
                body: "{}".to_string(),
            };
            let pre = auth_ctx
                .precheck_caller(&headers, None, Surface::Lan)
                .unwrap_err();
            let full = auth_ctx
                .authorize_caller(&req, None, Surface::Lan)
                .unwrap_err();
            assert_eq!(pre.0, 401);
            assert_eq!(pre, full);
        }
    }
}
