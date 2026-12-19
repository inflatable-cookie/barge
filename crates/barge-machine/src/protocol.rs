//! Shared daemon protocol documents. Daemon requests stay strict, while
//! response documents ignore unknown fields so additive daemon changes remain
//! compatible with older clients.
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};

use barge::run::{
    LogRef, OutputSpec, RunMode, RunOwner, RunPhase, RunResult, RunSourceMode, RunStage,
    RunVersion, SubmoduleMode, UserActivitySource,
};
use sha2::{Digest, Sha256};

use crate::{
    auth, SealedPayload, CANCEL_RESULT_SCHEMA, CANCEL_SCHEMA, CLIENTS_SCHEMA,
    CLIENT_REVOKED_SCHEMA, DAEMON_ERROR_SCHEMA, PAIR_APPROVED_SCHEMA, PAIR_DECISION_SCHEMA,
    PAIR_DENIED_SCHEMA, PAIR_PENDING_SCHEMA, PAIR_REQUEST_SCHEMA, PAIR_RESPONSE_SCHEMA,
    PAIR_STATUS_SCHEMA, POWER_REQUEST_SCHEMA, POWER_RESULT_SCHEMA, RUN_CANCEL_REQUEST_SCHEMA,
    RUN_CANCEL_RESPONSE_SCHEMA, RUN_FINISH_RESPONSE_SCHEMA, RUN_GIT_CREDENTIAL_REQUEST_SCHEMA,
    RUN_GIT_CREDENTIAL_RESPONSE_SCHEMA, RUN_HAVE_REQUEST_SCHEMA, RUN_HAVE_RESPONSE_SCHEMA,
    RUN_LOG_RESPONSE_SCHEMA, RUN_START_REQUEST_SCHEMA, RUN_START_RESPONSE_SCHEMA,
    RUN_STREAM_EVENT_SCHEMA, RUN_UPLOAD_REQUEST_SCHEMA, RUN_UPLOAD_RESPONSE_SCHEMA, STATE_SCHEMA,
};
use serde::{Deserialize, Serialize};

/// Live memory, CPU load and interactive session state reported by `barged`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineLoad {
    /// Available memory in bytes (`/proc/meminfo` `MemAvailable` on Linux).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_available_bytes: Option<u64>,
    /// Total physical memory in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_total_bytes: Option<u64>,
    /// Memory pressure as a fraction in `[0.0, 1.0]` (Linux PSI `some avg10` / 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_pressure: Option<f64>,
    /// 1-minute load average divided by online CPU cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_per_core: Option<f64>,
    /// Effective activity used for run placement, including manual presence controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_active: Option<bool>,
    /// Evidence source for `user_active`; `unknown` means the daemon could not determine it.
    #[serde(default)]
    pub user_active_source: UserActivitySource,
    /// More precise origin of `user_active_source`, such as `presence_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_active_via: Option<String>,
    /// Verbatim `source` string from the presence file that determined
    /// `user_active`, present only when `user_active_via` is `presence_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_source: Option<String>,
    /// The live client hold with the latest expiry, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_hold: Option<PresenceHold>,
    /// Whether a manual override is allowing runs regardless of desktop activity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub presence_override: bool,
    /// Expiry of the manual override in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_override_expires_at_unix_ms: Option<u64>,
}

/// A client presence hold reported in the load block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceHold {
    /// Expiry in Unix milliseconds.
    pub until_unix_ms: u64,
    /// Client-supplied explanation.
    pub reason: String,
    /// Authenticated client name.
    pub client: String,
}

/// Result of changing a presence hold or the presence-allow override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceResult {
    /// Response schema.
    pub schema: String,
    /// Expiry of the hold or override, or null after release or reset.
    pub until_unix_ms: Option<u64>,
}

impl MachineLoad {
    /// True when no live load field could be read.
    pub fn is_empty(&self) -> bool {
        self.mem_available_bytes.is_none()
            && self.mem_total_bytes.is_none()
            && self.mem_pressure.is_none()
            && self.load_per_core.is_none()
            && self.user_active.is_none()
    }
}

/// Configured podman image for remote runs, reported by `barged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunImage {
    /// Configured local image reference (for example `localhost/barge-run:fedora45`).
    pub reference: String,
    /// Image ID or digest reported by `podman image inspect`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// An operator-provided host path exposed in version 2 containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMount {
    /// Absolute host and container path.
    pub path: std::path::PathBuf,
    /// Whether the container may write to this path.
    #[serde(default)]
    pub writable: bool,
}

/// Machine state reported by `barged`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The document's schema, [`STATE_SCHEMA`].
    pub schema: String,
    /// The power state `barged` observed.
    pub power: PowerState,
    /// When that state was observed, in Unix milliseconds.
    pub observed_at_unix_ms: u64,
    /// The action counting down, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// The daemon's stable random machine ID.
    pub machine_id: String,
    /// The MAC address of the interface `barged` binds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// The broadcast address of the interface `barged` binds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broadcast: Option<Ipv4Addr>,
    /// The destination of the signed TCP state request on the LAN listener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_endpoint: Option<SocketAddr>,
    /// The node's MagicDNS name on the tailnet, when `barged` serves there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_name: Option<String>,
    /// The node's tailnet IPv4 address, when `barged` serves there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_ip: Option<Ipv4Addr>,
    /// Live memory, CPU load and interactive session state, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<MachineLoad>,
    /// Configured podman image for remote runs, when `runs.image` is set and
    /// requested via additive state opt-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_image: Option<RunImage>,
    /// Run mode, when remote runs are enabled and requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<RunMode>,
    /// Operator labels, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Number of active batch runs and services, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_runs: Option<u32>,
    /// Whether the daemon has a power backend, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_supported: Option<bool>,
    /// Daemon's static X25519 public key (64 lowercase hex chars) for sealing
    /// run secrets and relayed Git credentials, included in signed state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealing_public_key: Option<String>,
    /// When the daemon will release its post-run idle-sleep lock, requested
    /// with `?power=1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_awake_until_unix_ms: Option<u64>,
    /// Operator mounts, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_mounts: Vec<RunMount>,
    /// Run capabilities advertised by `barged`, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_capabilities: Vec<String>,
    /// Service capacity and live services, present only with runs=1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_services: Option<u32>,
    /// Live services, omitted when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<crate::ServiceStatus>,
    /// Operator-allowlisted image profile names, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_images: Vec<String>,
    /// Native-run isolation readiness on this daemon, requested with `?runs=1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_isolation: Option<NativeIsolationState>,
    /// Local evidence that the HTTP client verified the response MAC.
    #[serde(skip)]
    pub(crate) authenticated_key: Option<[u8; 32]>,
}

/// Whether a daemon can execute native (non-container) runs under its
/// configured isolation policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeIsolationState {
    /// True when native runs are ready to start; false when refused.
    pub ready: bool,
    /// Why native runs are refused, when `ready` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl State {
    /// A state with no pending action.
    pub fn new(power: PowerState, observed_at_unix_ms: u64) -> Self {
        Self {
            schema: STATE_SCHEMA.to_string(),
            power,
            observed_at_unix_ms,
            pending: None,
            machine_id: String::new(),
            mac: None,
            broadcast: None,
            lan_endpoint: None,
            tailscale_name: None,
            tailscale_ip: None,
            load: None,
            run_image: None,
            mode: None,
            labels: Vec::new(),
            active_runs: None,
            power_supported: None,
            sealing_public_key: None,
            keep_awake_until_unix_ms: None,
            run_mounts: Vec::new(),
            run_capabilities: Vec::new(),
            max_services: None,
            services: Vec::new(),
            run_images: Vec::new(),
            native_isolation: None,
            authenticated_key: None,
        }
    }

    /// Whether the HTTP client verified this state's response MAC.
    pub fn is_authenticated(&self) -> bool {
        self.authenticated_key.is_some()
    }

    /// Record live memory, load and user-activity metrics.
    pub fn with_load(mut self, load: Option<MachineLoad>) -> Self {
        self.load = load.filter(|entry| !entry.is_empty());
        self
    }

    /// Record the configured remote-run podman image.
    pub fn with_run_image(mut self, run_image: Option<RunImage>) -> Self {
        self.run_image = run_image;
        self
    }

    /// Record the end of an opt-in post-run idle-sleep lock.
    pub fn with_keep_awake_until(mut self, deadline_unix_ms: Option<u64>) -> Self {
        self.keep_awake_until_unix_ms = deadline_unix_ms;
        self
    }

    /// Record the node's tailnet identity, when `barged` serves on the tailnet.
    pub fn with_tailscale(mut self, name: Option<String>, ip: Option<Ipv4Addr>) -> Self {
        self.tailscale_name = name;
        self.tailscale_ip = ip;
        self
    }

    /// Record the action counting down, if any.
    pub fn with_pending(mut self, pending: Option<Pending>) -> Self {
        self.pending = pending;
        self
    }

    /// Record the daemon's stable machine ID.
    pub fn with_machine_id(mut self, machine_id: impl Into<String>) -> Self {
        self.machine_id = machine_id.into();
        self
    }

    /// Record the bound interface's MAC address.
    pub fn with_mac(mut self, mac: Option<String>) -> Self {
        self.mac = mac;
        self
    }

    /// Record the bound interface's broadcast address.
    pub fn with_broadcast(mut self, broadcast: Option<Ipv4Addr>) -> Self {
        self.broadcast = broadcast;
        self
    }
}

/// A power action that will fire when its deadline passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// The action that will fire.
    pub action: PowerActionKind,
    /// When it fires, in Unix milliseconds.
    pub deadline_unix_ms: u64,
}

/// The power state a machine was observed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    /// The machine is awake.
    Awake,
    /// The machine is asleep.
    Asleep,
    /// The state could not be observed.
    #[serde(other)]
    Unknown,
}

/// The closed set of power actions `barged` performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerActionKind {
    /// Suspend the machine.
    Sleep,
    /// Reboot the machine.
    Restart,
    /// Power the machine off.
    Shutdown,
    /// An action introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

impl PowerActionKind {
    /// The stable snake_case name used in documents and messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Restart => "restart",
            Self::Shutdown => "shutdown",
            Self::Unknown => "unknown",
        }
    }
}

/// The daemon's acceptance of a power request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerResult {
    /// The document's schema, [`POWER_RESULT_SCHEMA`].
    pub schema: String,
    /// The action accepted.
    pub action: PowerActionKind,
    /// When it will fire, in Unix milliseconds.
    pub deadline_unix_ms: u64,
}

impl PowerResult {
    /// The acceptance of `action`, firing at `deadline_unix_ms`.
    pub fn new(action: PowerActionKind, deadline_unix_ms: u64) -> Self {
        Self {
            schema: POWER_RESULT_SCHEMA.to_string(),
            action,
            deadline_unix_ms,
        }
    }
}

/// The daemon's answer to a cancel: whether a countdown was stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelResult {
    /// The document's schema, [`CANCEL_RESULT_SCHEMA`].
    pub schema: String,
    /// True when a countdown was stopped.
    pub cancelled: bool,
}

impl CancelResult {
    /// An answer saying whether a countdown was stopped.
    pub fn new(cancelled: bool) -> Self {
        Self {
            schema: CANCEL_RESULT_SCHEMA.to_string(),
            cancelled,
        }
    }
}

/// The daemon's error document; every non-2xx response carries one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonError {
    /// The document's schema, [`DAEMON_ERROR_SCHEMA`].
    pub schema: String,
    /// A stable machine-readable error name, for example `not_authorized`.
    pub error: String,
    /// The human-readable explanation.
    pub message: String,
}

impl DaemonError {
    /// An error document with a name and an explanation.
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            schema: DAEMON_ERROR_SCHEMA.to_string(),
            error: error.into(),
            message: message.into(),
        }
    }
}

/// A power request sent to `barged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerRequest {
    /// The document's schema, [`POWER_REQUEST_SCHEMA`].
    pub schema: String,
    /// The action requested.
    #[serde(deserialize_with = "deserialize_known_power_action")]
    pub action: PowerActionKind,
    /// The countdown length in seconds.
    pub delay_s: u32,
}

fn deserialize_known_power_action<'de, D>(
    deserializer: D,
) -> std::result::Result<PowerActionKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let action = PowerActionKind::deserialize(deserializer)?;
    if action == PowerActionKind::Unknown {
        return Err(serde::de::Error::custom("unknown power action"));
    }
    Ok(action)
}

impl PowerRequest {
    /// A request for `action` after `delay_s` seconds.
    pub fn new(action: PowerActionKind, delay_s: u32) -> Self {
        Self {
            schema: POWER_REQUEST_SCHEMA.to_string(),
            action,
            delay_s,
        }
    }
}

/// A cancel request sent to `barged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    /// The document's schema, [`CANCEL_SCHEMA`].
    pub schema: String,
}

impl Default for Cancel {
    fn default() -> Self {
        Self {
            schema: CANCEL_SCHEMA.to_string(),
        }
    }
}

/// First message of a v2 pairing, sent to `POST /v1/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairCommit {
    /// The v2 pairing request schema.
    pub schema: String,
    /// Display name of the client requesting pairing.
    pub client_name: String,
    /// SHA-256 commitment to the client's ephemeral public key.
    pub commitment: String,
}

/// Second message of a v2 pairing, sent to `POST /v1/pair/<id>/reveal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairReveal {
    /// The v2 pairing reveal schema.
    pub schema: String,
    /// The committed X25519 public key in lowercase hex.
    pub public_key: String,
}

/// A pairing request sent to `POST /v1/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairRequest {
    /// The document's schema, [`PAIR_REQUEST_SCHEMA`].
    pub schema: String,
    /// Display name of the client requesting pairing.
    pub client_name: String,
    /// Client's 32-byte X25519 public key as 64 lowercase hex characters.
    pub public_key: String,
}

impl PairRequest {
    /// Build a pairing initiation document.
    pub fn new(client_name: impl Into<String>, public_key: impl Into<String>) -> Self {
        Self {
            schema: PAIR_REQUEST_SCHEMA.to_string(),
            client_name: client_name.into(),
            public_key: public_key.into(),
        }
    }
}

/// `barged`'s response to `POST /v1/pair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResponse {
    /// The document's schema, [`PAIR_RESPONSE_SCHEMA`].
    pub schema: String,
    /// Unique identifier for polling and approval.
    pub request_id: String,
    /// Daemon's 32-byte ephemeral X25519 public key as 64 lowercase hex characters.
    pub public_key: String,
    /// When the pending pairing request expires, in Unix milliseconds.
    pub expires_at_unix_ms: u64,
}

impl PairResponse {
    /// Build a pairing response document.
    pub fn new(
        request_id: impl Into<String>,
        public_key: impl Into<String>,
        expires_at_unix_ms: u64,
    ) -> Self {
        Self {
            schema: PAIR_RESPONSE_SCHEMA.to_string(),
            request_id: request_id.into(),
            public_key: public_key.into(),
            expires_at_unix_ms,
        }
    }
}

/// State of a pairing request returned by `GET /v1/pair/<id>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairStatus {
    /// Waiting for approval.
    Pending,
    /// Approved; the client ID is assigned.
    Approved,
    /// Denied by an operator or trusted client.
    Denied,
    /// Not decided within the request's lifetime ([`crate::PAIR_TTL_MS`]).
    Expired,
    /// A status introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

/// `barged`'s response to `GET /v1/pair/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairStatusResponse {
    /// The document's schema, [`PAIR_STATUS_SCHEMA`].
    pub schema: String,
    /// The pairing request ID.
    pub request_id: String,
    /// Current status of the request.
    pub status: PairStatus,
    /// Assigned client ID once approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

impl PairStatusResponse {
    /// Build a pairing status document.
    pub fn new(
        request_id: impl Into<String>,
        status: PairStatus,
        client_id: Option<String>,
    ) -> Self {
        Self {
            schema: PAIR_STATUS_SCHEMA.to_string(),
            request_id: request_id.into(),
            status,
            client_id,
        }
    }
}

/// One pending pairing request returned by `GET /v1/pair/pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairRequest {
    /// The pairing request ID.
    pub request_id: String,
    /// Name of the client requesting pairing.
    pub client_name: String,
    /// Six-digit verification code.
    pub code: String,
    /// Creation time in Unix milliseconds.
    pub created_at_unix_ms: u64,
    /// Expiry time in Unix milliseconds.
    pub expires_at_unix_ms: u64,
}

/// `barged`'s response to `GET /v1/control-socket`, which it gives only to
/// callers on its own machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlSocketLocation {
    /// The document's schema, [`CONTROL_SOCKET_SCHEMA`](crate::CONTROL_SOCKET_SCHEMA).
    pub schema: String,
    /// Where that daemon serves its control socket.
    pub socket: std::path::PathBuf,
}

/// `barged`'s response to `GET /v1/pair/pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairList {
    /// The document's schema, [`PAIR_PENDING_SCHEMA`].
    pub schema: String,
    /// Currently pending, unexpired pairing requests.
    pub requests: Vec<PendingPairRequest>,
}

impl PendingPairList {
    /// Build a pending pairing list document.
    pub fn new(requests: Vec<PendingPairRequest>) -> Self {
        Self {
            schema: PAIR_PENDING_SCHEMA.to_string(),
            requests,
        }
    }
}

/// Optional body for `POST /v1/pair/<id>/approve` and `POST /v1/pair/<id>/deny`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairDecision {
    /// The document's schema, [`PAIR_DECISION_SCHEMA`].
    pub schema: String,
}

impl Default for PairDecision {
    fn default() -> Self {
        Self {
            schema: PAIR_DECISION_SCHEMA.to_string(),
        }
    }
}

/// A paired client's public metadata (never includes the key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    /// The client's unique ID sent in `x-barge-client-id`.
    pub id: String,
    /// The client's display name.
    pub name: String,
    /// When the client paired (or migrated), in Unix milliseconds.
    pub paired_at_unix_ms: u64,
}

/// `barged`'s response to `POST /v1/pair/<id>/approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairApproved {
    /// The document's schema, [`PAIR_APPROVED_SCHEMA`].
    pub schema: String,
    /// The approved pairing request ID.
    pub request_id: String,
    /// The newly registered client metadata.
    pub client: PairedClient,
}

impl PairApproved {
    /// Build an approval response document.
    pub fn new(request_id: impl Into<String>, client: PairedClient) -> Self {
        Self {
            schema: PAIR_APPROVED_SCHEMA.to_string(),
            request_id: request_id.into(),
            client,
        }
    }
}

/// `barged`'s response to `POST /v1/pair/<id>/deny`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairDenied {
    /// The document's schema, [`PAIR_DENIED_SCHEMA`].
    pub schema: String,
    /// The denied pairing request ID.
    pub request_id: String,
}

impl PairDenied {
    /// Build a denial response document.
    pub fn new(request_id: impl Into<String>) -> Self {
        Self {
            schema: PAIR_DENIED_SCHEMA.to_string(),
            request_id: request_id.into(),
        }
    }
}

/// `barged`'s response to `GET /v1/clients`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientList {
    /// The document's schema, [`CLIENTS_SCHEMA`].
    pub schema: String,
    /// All paired clients (without keys).
    pub clients: Vec<PairedClient>,
}

impl ClientList {
    /// Build a client list document.
    pub fn new(clients: Vec<PairedClient>) -> Self {
        Self {
            schema: CLIENTS_SCHEMA.to_string(),
            clients,
        }
    }
}

/// `barged`'s response to `DELETE /v1/clients/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRevoked {
    /// The document's schema, [`CLIENT_REVOKED_SCHEMA`].
    pub schema: String,
    /// The ID of the revoked client.
    pub client_id: String,
}

impl ClientRevoked {
    /// Build a client revocation document.
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            schema: CLIENT_REVOKED_SCHEMA.to_string(),
            client_id: client_id.into(),
        }
    }
}

/// Request sent to `POST /v1/runs/have` to ask which commits the daemon's bare
/// mirror of `repo` already contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunHaveRequest {
    /// The document's schema, [`RUN_HAVE_REQUEST_SCHEMA`].
    pub schema: String,
    /// Repository URL or stable identifier.
    pub repo: String,
    /// Candidate commit SHAs to probe in the mirror.
    pub commits: Vec<String>,
}

impl RunHaveRequest {
    /// Build a mirror commit-probe request.
    pub fn new(repo: impl Into<String>, commits: Vec<String>) -> Self {
        Self {
            schema: RUN_HAVE_REQUEST_SCHEMA.to_string(),
            repo: repo.into(),
            commits,
        }
    }
}

/// `barged`'s response to `POST /v1/runs/have`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHaveResponse {
    /// The document's schema, [`RUN_HAVE_RESPONSE_SCHEMA`].
    pub schema: String,
    /// Repository URL or stable identifier.
    pub repo: String,
    /// Subset of requested commits already present in the mirror.
    pub have: Vec<String>,
    /// Seed pack byte limit. Presence also advertises binary source uploads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seed_bytes: Option<u64>,
}

impl RunHaveResponse {
    /// Build a mirror commit-probe response.
    pub fn new(repo: impl Into<String>, have: Vec<String>) -> Self {
        Self {
            schema: RUN_HAVE_RESPONSE_SCHEMA.to_string(),
            repo: repo.into(),
            have,
            max_seed_bytes: None,
        }
    }
}

/// Metadata at the start of a binary source upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSourceUpload {
    /// The document's schema, `barge.run-source-upload/1`.
    pub schema: String,
    /// Run request ID shared with the start request.
    pub request_id: String,
    /// Repository URL or stable identifier.
    pub repo: String,
    /// Encoding of the source bytes following the metadata.
    pub source: RunSourceEncoding,
    /// Number of source bytes.
    pub source_bytes: u64,
    /// Number of raw patch bytes following the source.
    pub patch_bytes: u64,
}

/// Source encodings supported by the binary upload endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunSourceEncoding {
    /// Git bundle.
    Bundle {},
    /// Gzip-compressed Git tree archive.
    ArchiveGzip {},
    /// Self-contained Git pack from a shallow repository.
    Seed {
        /// Full ID of the commit to pin in the mirror.
        base: String,
        /// Full IDs of the shallow commits reachable from the base.
        boundaries: Vec<String>,
    },
}

/// Request sent to `POST /v1/runs/upload` carrying missing git objects as a
/// bundle or a tree archive, and/or an optional binary patch for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunUploadRequest {
    /// The document's schema, [`RUN_UPLOAD_REQUEST_SCHEMA`].
    pub schema: String,
    /// Caller-assigned run request ID that associates a staged patch or archive with `start`.
    pub request_id: String,
    /// Repository URL or stable identifier.
    pub repo: String,
    /// Base64-encoded git bundle of objects missing from the remote mirror.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_base64: Option<String>,
    /// Base64-encoded tar archive of the base tree (shallow checkout fallback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_base64: Option<String>,
    /// Base64-encoded `git diff --binary` patch to apply on top of `base`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_base64: Option<String>,
}

impl RunUploadRequest {
    /// Build an upload request for `request_id` and `repo`.
    pub fn new(
        request_id: impl Into<String>,
        repo: impl Into<String>,
        bundle_base64: Option<String>,
        patch_base64: Option<String>,
    ) -> Self {
        Self {
            schema: RUN_UPLOAD_REQUEST_SCHEMA.to_string(),
            request_id: request_id.into(),
            repo: repo.into(),
            bundle_base64,
            archive_base64: None,
            patch_base64,
        }
    }

    /// Attach a base64-encoded tar archive of the base tree.
    pub fn with_archive(mut self, archive_base64: Option<String>) -> Self {
        self.archive_base64 = archive_base64;
        self
    }
}

/// `barged`'s response to `POST /v1/runs/upload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunUploadResponse {
    /// The document's schema, [`RUN_UPLOAD_RESPONSE_SCHEMA`].
    pub schema: String,
    /// The run request ID associated with this upload.
    pub request_id: String,
    /// Repository URL or stable identifier.
    pub repo: String,
    /// True when a git bundle was applied to the bare mirror.
    pub bundle_applied: bool,
    /// SHA-256 digest (`sha256:<hex>`) of the staged tree archive, when one was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_digest: Option<String>,
    /// SHA-256 digest (`sha256:<hex>`) of the seed pack, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_digest: Option<String>,
    /// SHA-256 digest (`sha256:<hex>`) of the staged patch, when one was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_digest: Option<String>,
}

impl RunUploadResponse {
    /// Build an upload acknowledgement.
    pub fn new(
        request_id: impl Into<String>,
        repo: impl Into<String>,
        bundle_applied: bool,
        patch_digest: Option<String>,
    ) -> Self {
        Self {
            schema: RUN_UPLOAD_RESPONSE_SCHEMA.to_string(),
            request_id: request_id.into(),
            repo: repo.into(),
            bundle_applied,
            archive_digest: None,
            seed_digest: None,
            patch_digest,
        }
    }

    /// Record the SHA-256 digest of the staged tree archive.
    pub fn with_archive_digest(mut self, archive_digest: Option<String>) -> Self {
        self.archive_digest = archive_digest;
        self
    }
}

/// Request sent to `POST /v1/runs/start` to execute a command in a Barge build
/// area on a specific repo slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunStartRequest {
    /// The document's schema, [`RUN_START_REQUEST_SCHEMA`].
    pub schema: String,
    /// Unique identifier for this run, used for streaming, cancel, result and log lookup.
    pub request_id: String,
    /// Repository URL or stable identifier.
    pub repo: String,
    /// Base commit SHA to check out from the bare mirror.
    pub base: String,
    /// Expected tree identity (`git write-tree` SHA, or `<head>+<write-tree>`).
    pub expected_tree: String,
    /// Omitted means legacy execution (version 1).
    #[serde(default, skip_serializing_if = "RunVersion::is_legacy")]
    pub version: RunVersion,
    /// Version 2 only. Argument vector to run before the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<Vec<String>>,
    /// Command argument vector, executed directly with no shell.
    pub command: Vec<String>,
    /// Working directory inside the checkout, relative with `/` separators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Version 2 only. Disable networking for the command in Podman.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command_offline: bool,
    /// Explicit environment overrides, subject to the daemon's reserved names.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Required labels, checked again by the daemon before starting the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_labels: Vec<String>,
    /// Named image profile from the daemon's operator allowlist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Wall-clock execution budget in milliseconds.
    pub budget_ms: u64,
    /// Slot number from the caller's machine lease; concurrent runs on the same
    /// repo plus slot are refused.
    pub slot: u32,
    /// Who owns this run.
    pub owner: RunOwner,
    /// Files to collect from the work tree after the command ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputSpec>,
    /// The cap on all collected output bytes together. Required with `outputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs_max_bytes: Option<u64>,
    /// How the source tree was uploaded. Omitted for the default bundle mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_known_run_source_mode"
    )]
    pub source_mode: Option<RunSourceMode>,
    /// Sealed named secrets bound to this run ID, machine ID and request digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_secrets: Option<SealedPayload>,
    /// Phases for which the initiator offers on-demand Git credential relay.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_known_run_phases"
    )]
    pub git_relay_phases: Vec<RunPhase>,
    /// Allowed hosts for on-demand Git credential relay and SSH-to-HTTPS rewriting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_relay_hosts: Vec<String>,
    /// Version 2 only. Submodule materialisation policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodules: Option<SubmoduleMode>,
}

fn deserialize_known_run_source_mode<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<RunSourceMode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let source_mode = Option::<RunSourceMode>::deserialize(deserializer)?;
    if source_mode == Some(RunSourceMode::Unknown) {
        return Err(serde::de::Error::custom("unknown run source mode"));
    }
    Ok(source_mode)
}

fn deserialize_known_run_phases<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<RunPhase>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let phases = Vec::<RunPhase>::deserialize(deserializer)?;
    if phases.contains(&RunPhase::Unknown) {
        return Err(serde::de::Error::custom("unknown run phase"));
    }
    Ok(phases)
}

impl RunStartRequest {
    /// Build a start-run request.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        request_id: impl Into<String>,
        repo: impl Into<String>,
        base: impl Into<String>,
        expected_tree: impl Into<String>,
        command: Vec<String>,
        env: BTreeMap<String, String>,
        budget_ms: u64,
        slot: u32,
        owner: RunOwner,
    ) -> Self {
        Self {
            schema: RUN_START_REQUEST_SCHEMA.to_string(),
            request_id: request_id.into(),
            repo: repo.into(),
            base: base.into(),
            expected_tree: expected_tree.into(),
            version: RunVersion::default(),
            prepare: None,
            command,
            cwd: None,
            command_offline: false,
            env,
            required_labels: Vec::new(),
            image: None,
            budget_ms,
            slot,
            owner,
            outputs: Vec::new(),
            outputs_max_bytes: None,
            source_mode: None,
            sealed_secrets: None,
            git_relay_phases: Vec::new(),
            git_relay_hosts: Vec::new(),
            submodules: None,
        }
    }

    /// Canonical SHA-256 digest (`sha256:<hex>`) of all non-secret fields of
    /// this request, used as associated data when sealing secrets and Git
    /// credential relay answers.
    pub fn request_digest(&self) -> String {
        let mut canonical = self.clone();
        canonical.sealed_secrets = None;
        let encoded = serde_json::to_vec(&canonical).unwrap_or_default();
        format!("sha256:{}", auth::hex(&Sha256::digest(&encoded)))
    }
}

/// `barged`'s response to `POST /v1/runs/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStartResponse {
    /// The document's schema, [`RUN_START_RESPONSE_SCHEMA`].
    pub schema: String,
    /// The accepted run request ID.
    pub request_id: String,
    /// Path to stream live events over chunked HTTP (`GET`).
    pub stream_path: String,
    /// Path to fetch the final [`RunFinishResponse`] (`GET`).
    pub result_path: String,
    /// Path to cancel the run (`POST`).
    pub cancel_path: String,
}

impl RunStartResponse {
    /// Build a start-run acceptance document.
    pub fn new(request_id: impl Into<String>) -> Self {
        let request_id = request_id.into();
        Self {
            schema: RUN_START_RESPONSE_SCHEMA.to_string(),
            stream_path: format!("/v1/runs/{request_id}/stream"),
            result_path: format!("/v1/runs/{request_id}/result"),
            cancel_path: format!("/v1/runs/{request_id}/cancel"),
            request_id,
        }
    }
}

/// Which output pipe produced a streamed chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
    /// A stream introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

/// One event emitted on the chunked NDJSON stream `GET /v1/runs/<id>/stream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStreamEvent {
    /// The document's schema, [`RUN_STREAM_EVENT_SCHEMA`].
    pub schema: String,
    /// Monotonic sequence number within this stream, starting at 1.
    pub seq: u64,
    /// Event timestamp in Unix milliseconds.
    pub timestamp_unix_ms: u64,
    /// Event payload.
    pub event: RunStreamEventKind,
}

impl RunStreamEvent {
    /// Build a streamed run event.
    pub fn new(seq: u64, timestamp_unix_ms: u64, event: RunStreamEventKind) -> Self {
        Self {
            schema: RUN_STREAM_EVENT_SCHEMA.to_string(),
            seq,
            timestamp_unix_ms,
            event,
        }
    }
}

/// Payload of a [`RunStreamEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunStreamEventKind {
    /// Execution entered a new stage (`syncing`, `toolchain`, `running`).
    Stage {
        /// The stage now running.
        stage: RunStage,
    },
    /// A chunk of live command output.
    Output {
        /// Whether the bytes came from stdout or stderr.
        stream: RunOutputStream,
        /// Base64-encoded raw output bytes.
        data_base64: String,
    },
    /// On-demand Git credential request emitted during a relay-enabled phase.
    GitCredentialRequest {
        /// Unique ID of this credential request, bound into the sealed answer.
        credential_id: String,
        /// Phase requesting the credential.
        phase: RunPhase,
        /// Git credential protocol (for example `"https"`).
        protocol: String,
        /// Git credential host (for example `"github.com"`).
        host: String,
        /// Optional Git credential path (for example `"owner/repo.git"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Terminal event carrying the complete [`RunResult`].
    Finished {
        /// Final run result, outcome and log reference.
        result: Box<RunResult>,
    },
    /// An event introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

/// Request sent to `POST /v1/runs/<id>/git-credential` answering one
/// [`RunStreamEventKind::GitCredentialRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunGitCredentialRequest {
    /// The document's schema, [`RUN_GIT_CREDENTIAL_REQUEST_SCHEMA`].
    pub schema: String,
    /// The credential request ID from the stream event.
    pub credential_id: String,
    /// Sealed [`crate::RelayedGitCredential`], or `None` when refused or unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<SealedPayload>,
    /// Human-readable refusal reason when `sealed` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_reason: Option<String>,
}

impl RunGitCredentialRequest {
    /// Build an allowed credential relay answer carrying `sealed`.
    pub fn allow(credential_id: impl Into<String>, sealed: SealedPayload) -> Self {
        Self {
            schema: RUN_GIT_CREDENTIAL_REQUEST_SCHEMA.to_string(),
            credential_id: credential_id.into(),
            sealed: Some(sealed),
            refused_reason: None,
        }
    }

    /// Build a refused credential relay answer.
    pub fn refuse(credential_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            schema: RUN_GIT_CREDENTIAL_REQUEST_SCHEMA.to_string(),
            credential_id: credential_id.into(),
            sealed: None,
            refused_reason: Some(reason.into()),
        }
    }
}

/// `barged`'s response to `POST /v1/runs/<id>/git-credential`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunGitCredentialResponse {
    /// The document's schema, [`RUN_GIT_CREDENTIAL_RESPONSE_SCHEMA`].
    pub schema: String,
    /// The run request ID.
    pub request_id: String,
    /// The credential request ID that was answered.
    pub credential_id: String,
    /// True when the answer was delivered to a waiting credential request.
    pub accepted: bool,
}

impl RunGitCredentialResponse {
    /// Build a git-credential relay response.
    pub fn new(
        request_id: impl Into<String>,
        credential_id: impl Into<String>,
        accepted: bool,
    ) -> Self {
        Self {
            schema: RUN_GIT_CREDENTIAL_RESPONSE_SCHEMA.to_string(),
            request_id: request_id.into(),
            credential_id: credential_id.into(),
            accepted,
        }
    }
}

/// Request sent to `POST /v1/runs/<id>/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCancelRequest {
    /// The document's schema, [`RUN_CANCEL_REQUEST_SCHEMA`].
    pub schema: String,
}

impl Default for RunCancelRequest {
    fn default() -> Self {
        Self {
            schema: RUN_CANCEL_REQUEST_SCHEMA.to_string(),
        }
    }
}

/// `barged`'s response to `POST /v1/runs/<id>/cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCancelResponse {
    /// The document's schema, [`RUN_CANCEL_RESPONSE_SCHEMA`].
    pub schema: String,
    /// The run request ID.
    pub request_id: String,
    /// True when cancellation was signalled to an active run.
    pub cancelled: bool,
}

impl RunCancelResponse {
    /// Build a run-cancel response.
    pub fn new(request_id: impl Into<String>, cancelled: bool) -> Self {
        Self {
            schema: RUN_CANCEL_RESPONSE_SCHEMA.to_string(),
            request_id: request_id.into(),
            cancelled,
        }
    }
}

/// `barged`'s response to `GET /v1/runs/<id>/result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFinishResponse {
    /// The document's schema, [`RUN_FINISH_RESPONSE_SCHEMA`].
    pub schema: String,
    /// The run request ID.
    pub request_id: String,
    /// Final execution result, including [`barge::run::RunOutcome`] and [`LogRef`].
    pub result: RunResult,
}

impl RunFinishResponse {
    /// Build a final run-result document.
    pub fn new(request_id: impl Into<String>, result: RunResult) -> Self {
        Self {
            schema: RUN_FINISH_RESPONSE_SCHEMA.to_string(),
            request_id: request_id.into(),
            result,
        }
    }
}

/// `barged`'s response to `GET /v1/runs/logs/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLogResponse {
    /// The document's schema, [`RUN_LOG_RESPONSE_SCHEMA`].
    pub schema: String,
    /// Reference matching the fetched log's digest and location.
    pub log: LogRef,
    /// Base64-encoded full raw log bytes.
    pub content_base64: String,
}

impl RunLogResponse {
    /// Build a fetched log response.
    pub fn new(log: LogRef, content_base64: impl Into<String>) -> Self {
        Self {
            schema: RUN_LOG_RESPONSE_SCHEMA.to_string(),
            log,
            content_base64: content_base64.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge::run::{OutputStatus, RunOutcome};

    #[test]
    fn active_run_count_is_additive() {
        let old = r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"m1"}"#;
        let mut state: State = serde_json::from_str(old).unwrap();
        assert_eq!(state.active_runs, None);
        assert!(serde_json::to_value(&state)
            .unwrap()
            .get("active_runs")
            .is_none());
        state.active_runs = Some(2);
        assert_eq!(
            serde_json::from_value::<State>(serde_json::to_value(state).unwrap())
                .unwrap()
                .active_runs,
            Some(2)
        );
    }

    #[test]
    fn older_machine_load_defaults_to_automatic_presence() {
        let load: MachineLoad =
            serde_json::from_str(r#"{"user_active":true,"user_active_source":"idle_monitor"}"#)
                .unwrap();
        assert_eq!(load.user_active, Some(true));
        assert_eq!(load.user_active_source, UserActivitySource::IdleMonitor);
        assert!(!load.presence_override);
        assert_eq!(load.presence_override_expires_at_unix_ms, None);
        assert_eq!(load.presence_source, None);
    }

    #[test]
    fn presence_source_is_additive_and_verbatim() {
        let load: MachineLoad = serde_json::from_str(
            r#"{"user_active":true,"user_active_source":"idle_monitor","user_active_via":"presence_file","presence_source":"inhibitor"}"#,
        )
        .unwrap();
        assert_eq!(load.user_active_via.as_deref(), Some("presence_file"));
        assert_eq!(load.presence_source.as_deref(), Some("inhibitor"));
        let value = serde_json::to_value(&load).unwrap();
        assert_eq!(value["presence_source"], "inhibitor");
        let round_tripped: MachineLoad = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped.presence_source.as_deref(), Some("inhibitor"));

        // Omitted otherwise: a hold reports no presence source.
        let held: MachineLoad = serde_json::from_str(
            r#"{"user_active":true,"user_active_source":"idle_monitor","user_active_via":"hold"}"#,
        )
        .unwrap();
        assert_eq!(held.presence_source, None);
        assert!(serde_json::to_value(&held)
            .unwrap()
            .get("presence_source")
            .is_none());
    }

    #[test]
    fn response_enums_tolerate_future_values() {
        let state: State = serde_json::from_str(
            r#"{
                "schema":"barge.machine-state/2",
                "power":"future_power",
                "observed_at_unix_ms":42,
                "pending":{"action":"future_action","deadline_unix_ms":50},
                "machine_id":"m1",
                "load":{"user_active":true,"user_active_source":"future_source"},
                "mode":"future_mode"
            }"#,
        )
        .unwrap();
        assert_eq!(state.power, PowerState::Unknown);
        assert_eq!(state.pending.unwrap().action, PowerActionKind::Unknown);
        let load = state.load.unwrap();
        assert_eq!(load.user_active_source, UserActivitySource::Unknown);
        assert_eq!(load.user_active_via, None);
        assert_eq!(load.presence_source, None);
        assert_eq!(state.mode, Some(RunMode::Unknown));

        assert_eq!(
            serde_json::from_str::<PairStatus>("\"future_status\"").unwrap(),
            PairStatus::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunMode>("\"future_mode\"").unwrap(),
            RunMode::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunPhase>("\"future_phase\"").unwrap(),
            RunPhase::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunSourceMode>("\"future_source\"").unwrap(),
            RunSourceMode::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunStage>("\"future_stage\"").unwrap(),
            RunStage::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunOutcome>(r#"{"kind":"future_outcome"}"#).unwrap(),
            RunOutcome::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunOutputStream>("\"future_stream\"").unwrap(),
            RunOutputStream::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunStreamEventKind>(r#"{"kind":"future_event"}"#).unwrap(),
            RunStreamEventKind::Unknown
        );
        assert_eq!(
            serde_json::from_str::<OutputStatus>("\"future_output_status\"").unwrap(),
            OutputStatus::Unknown
        );
        assert_eq!(
            serde_json::from_str::<RunStreamEventKind>(
                r#"{"kind":"stage","stage":"future_stage"}"#
            )
            .unwrap(),
            RunStreamEventKind::Stage {
                stage: RunStage::Unknown
            }
        );
    }

    #[test]
    fn request_enums_remain_strict() {
        assert!(serde_json::from_str::<PowerRequest>(
            r#"{"schema":"barge.power-request/1","action":"future_action","delay_s":1}"#
        )
        .is_err());

        let mut request = RunStartRequest::new(
            "run-1",
            "repo",
            "base",
            "tree",
            vec!["true".into()],
            BTreeMap::new(),
            1_000,
            0,
            RunOwner::Worktree("lease-1".into()),
        );
        request.source_mode = Some(RunSourceMode::Unknown);
        assert!(
            serde_json::from_str::<RunStartRequest>(&serde_json::to_string(&request).unwrap())
                .is_err()
        );

        request.source_mode = None;
        request.git_relay_phases = vec![RunPhase::Unknown];
        assert!(
            serde_json::from_str::<RunStartRequest>(&serde_json::to_string(&request).unwrap())
                .is_err()
        );
    }
}
