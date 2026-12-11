//! The client for `barged`: HTTP calls over plain HTTP and the confirmation
//! rule the CLI's human path applies.
//!
//! Transport failures are [`ErrorKind::Unreachable`] and never collapse into a
//! power state: a daemon that does not answer is reported unreachable, so an
//! absent or sleeping machine is never shown as something it was not observed
//! to be (docs/knowledge/machines.md, "Behaviour").

use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};

use ureq::Timeout;

#[cfg(unix)]
mod control;
mod logs;
#[cfg(feature = "async")]
mod tunnel;

#[cfg(unix)]
pub use control::CONTROL_SOCKET_NAME;

use crate::auth::{self, ResponseMac};
use crate::{
    Cancel, CancelResult, ClientList, ClientRevoked, DaemonError, Error, ErrorKind, Machine,
    PairApproved, PairDecision, PairDenied, PairRequest, PairResponse, PairStatusResponse,
    PendingPairList, PowerActionKind, PowerRequest, PowerResult, PresenceResult, Result, State,
    CANCEL_RESULT_SCHEMA, CLIENTS_SCHEMA, CLIENT_REVOKED_SCHEMA, MAX_POWER_DELAY_S,
    PAIR_APPROVED_SCHEMA, PAIR_DENIED_SCHEMA, PAIR_PENDING_SCHEMA, PAIR_RESPONSE_SCHEMA,
    PAIR_STATUS_SCHEMA, POWER_RESULT_SCHEMA, PRESENCE_ALLOW_TTL_S, PRESENCE_RESULT_SCHEMA,
    RUN_OUTPUT_SHA256_HEADER, STATE_SCHEMA,
};

const TIMEOUT: Duration = Duration::from_secs(5);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(90);
const SOURCE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(900);
/// A retained output can be a gigabyte, so its whole transfer gets longer.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(900);
const RUNS_PATH: &str = "/v1/runs";
const UPLOAD_PATH: &str = "/v1/runs/upload";
const STATE_PATH: &str = "/v1/state";
const STATE_WITH_LOAD_PATH: &str = "/v1/state?load=1";
const POWER_PATH: &str = "/v1/power";
const CANCEL_PATH: &str = "/v1/power/cancel";
const PAIR_PATH: &str = "/v1/pair";
const PAIR_PENDING_PATH: &str = "/v1/pair/pending";
const CLIENTS_PATH: &str = "/v1/clients";

#[cfg(feature = "testing")]
thread_local! {
    static COMPLETION_PEER: std::cell::Cell<Option<std::net::SocketAddr>> =
        const { std::cell::Cell::new(None) };
}

/// Let a loopback fixture complete ordinary HTTP requests within the test
/// runner's budget, independently of the short production transport deadline.
/// Applies only to the given loopback listener on the calling thread.
#[cfg(feature = "testing")]
pub fn with_loopback_completion<T>(peer: std::net::SocketAddr, test: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::net::SocketAddr>);

    impl Drop for Restore {
        fn drop(&mut self) {
            COMPLETION_PEER.set(self.0);
        }
    }

    let _restore = Restore(COMPLETION_PEER.replace(peer.ip().is_loopback().then_some(peer)));
    test()
}

fn short_request_timeout(_base: &str) -> Option<Duration> {
    #[cfg(feature = "testing")]
    if COMPLETION_PEER.get().is_some_and(|peer| {
        _base
            .strip_prefix("http://")
            .and_then(|addr| addr.parse().ok())
            == Some(peer)
    }) {
        return None;
    }
    Some(TIMEOUT)
}

struct AuthHeaders<'a> {
    client_id: Option<&'a str>,
    timestamp: String,
    nonce: String,
    signature: String,
}

type HttpResponse = ureq::http::Response<ureq::Body>;

struct JsonResponse {
    status: u16,
    body: String,
    authenticated: bool,
    keepalive: bool,
}

/// A client for one machine's `barged`.
#[derive(Clone)]
pub struct DaemonClient {
    agent: ureq::Agent,
    connect_timeout: Option<Duration>,
    base: String,
    client_id: Option<String>,
    key: Option<Vec<u8>>,
    require_response_mac: Arc<AtomicBool>,
    expected_identity: Option<crate::registry::DaemonPin>,
    /// Set for the local control socket, which replaces HTTP over TCP.
    socket: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for DaemonClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonClient")
            .field("base", &self.base)
            .field("client_id", &self.client_id)
            .field("lan", &self.key.is_some())
            .finish_non_exhaustive()
    }
}

fn build_agent(connect_timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .timeout_connect(connect_timeout)
        .proxy(None)
        .max_redirects(0)
        // Status codes are the protocol's, not the transport's: the daemon's
        // error document explains a refusal.
        .http_status_as_error(false)
        .build()
        .into()
}

impl DaemonClient {
    /// A client for an explicit base URL, for example `http://127.0.0.1:9777`.
    pub fn at(base: impl Into<String>) -> Self {
        Self {
            agent: build_agent(None),
            connect_timeout: None,
            base: base.into(),
            client_id: None,
            key: None,
            require_response_mac: Arc::default(),
            expected_identity: None,
            socket: None,
        }
    }

    /// Give up on making the connection after `timeout`. A route that cannot
    /// connect in time is abandoned for the next one, and nothing was sent.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self.agent = build_agent(Some(timeout));
        self
    }

    /// A client for the address a registered machine records.
    pub fn for_machine(machine: &Machine) -> Self {
        let host = machine.daemon_host();
        let host = bracket_host(host);
        Self::at(format!("http://{host}:{}", machine.daemon_port())).with_machine_identity(machine)
    }

    /// Authenticate requests using a legacy shared LAN key (no client ID header).
    pub fn with_key(mut self, key: Vec<u8>) -> Self {
        self.client_id = None;
        self.key = Some(key);
        self
    }

    /// Authenticate requests using a per-client ID and LAN key.
    pub fn with_client_key(mut self, client_id: impl Into<String>, key: Vec<u8>) -> Self {
        self.client_id = Some(client_id.into());
        self.key = Some(key);
        self
    }

    /// Connect to a daemon at a discovered address, without authentication.
    pub fn for_address(address: &str, port: u16) -> Self {
        Self::at(format!("http://{}:{port}", bracket_host(address)))
    }

    /// Connect to the machine's LAN hostname using a legacy shared key.
    pub fn for_lan(machine: &Machine, key: Vec<u8>) -> Self {
        let host = machine.hostname();
        let host = bracket_host(host);
        Self::at(format!("http://{host}:{}", machine.daemon_port()))
            .with_key(key)
            .with_machine_identity(machine)
    }

    /// Connect to the machine's LAN hostname using a per-client ID and key.
    pub fn for_lan_client(machine: &Machine, client_id: Option<String>, key: Vec<u8>) -> Self {
        let host = bracket_host(machine.hostname());
        Self::at(format!("http://{host}:{}", machine.daemon_port()))
            .with_credentials(client_id, key)
            .with_machine_identity(machine)
    }

    /// Connect to the machine's tailnet name `name` with a paired client's
    /// credentials. The same credentials sign requests on either route.
    pub fn for_tailnet_client(
        machine: &Machine,
        name: &str,
        client_id: Option<String>,
        key: Vec<u8>,
    ) -> Self {
        let host = bracket_host(name);
        Self::at(format!("http://{host}:{}", machine.daemon_port()))
            .with_credentials(client_id, key)
            .with_machine_identity(machine)
    }

    pub(crate) fn with_machine_identity(mut self, machine: &Machine) -> Self {
        self.expected_identity = machine.daemon_pin().cloned();
        self
    }

    /// Sign requests as `client_id` (or the legacy shared key when `None`).
    fn with_credentials(mut self, client_id: Option<String>, key: Vec<u8>) -> Self {
        self.client_id = client_id;
        self.key = Some(key);
        self
    }

    /// Connect to the machine's LAN hostname without authentication (for pairing).
    pub fn for_lan_unauthenticated(machine: &Machine) -> Self {
        let host = bracket_host(machine.hostname());
        Self::at(format!("http://{host}:{}", machine.daemon_port()))
    }

    fn auth_headers(
        &self,
        method: &str,
        path: &str,
        sha256: &str,
    ) -> Result<Option<AuthHeaders<'_>>> {
        let Some(key) = &self.key else {
            return Ok(None);
        };
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| Error::new(ErrorKind::Io, e.to_string()))?
            .as_secs()
            .to_string();
        let nonce = crate::auth::hex(
            &crate::auth::random(16).map_err(|e| Error::new(ErrorKind::Io, e.to_string()))?,
        );
        let signature = crate::auth::sign_digest(key, method, path, &timestamp, &nonce, sha256)
            .ok_or_else(|| Error::new(ErrorKind::Io, "cannot sign request"))?;
        Ok(Some(AuthHeaders {
            client_id: self.client_id.as_deref(),
            timestamp,
            nonce,
            signature,
        }))
    }

    /// The base URL this client dials; also the name an error reports.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// `GET /v1/state`.
    pub fn state(&self) -> Result<State> {
        self.read_state(STATE_PATH)
    }

    /// `GET /v1/state?load=1`, including the optional live load block.
    pub fn state_with_load(&self) -> Result<State> {
        self.read_state(STATE_WITH_LOAD_PATH)
    }

    /// `GET /v1/state?load=1&power=1`, including presence and the awake deadline.
    pub fn state_with_load_and_power(&self) -> Result<State> {
        self.read_state("/v1/state?load=1&power=1")
    }

    /// `GET /v1/state?load=1&runs=1`, including load and run metadata.
    pub fn state_with_runs(&self) -> Result<State> {
        self.read_state("/v1/state?load=1&runs=1")
    }

    /// `GET /v1/state?load=1&runs=1&power=1`, including load, run metadata
    /// and the opt-in post-run awake deadline.
    pub fn state_with_runs_and_power(&self) -> Result<State> {
        self.read_state("/v1/state?load=1&runs=1&power=1")
    }

    /// `GET /v1/state?power=1`, including the post-run awake deadline.
    pub fn state_with_power(&self) -> Result<State> {
        self.read_state("/v1/state?power=1")
    }

    fn read_state(&self, path: &str) -> Result<State> {
        let response = self.get_json(path, true)?;
        let mut state: State = self.decode(response.status, &response.body, STATE_SCHEMA)?;
        if response.authenticated {
            if let Some(expected) = &self.expected_identity {
                expected.check(&state)?;
            }
            state.authenticated_key = self.key.as_deref().map(auth::key_fingerprint);
        }
        Ok(state)
    }

    /// Set or refresh this client's bounded presence hold.
    pub fn presence_hold(&self, ttl: Duration, reason: &str) -> Result<PresenceResult> {
        if ttl.subsec_nanos() != 0 || !(30..=900).contains(&ttl.as_secs()) {
            return Err(Error::usage(
                "presence hold duration must be 30-900 whole seconds",
            ));
        }
        let body = serde_json::json!({"ttl_s": ttl.as_secs(), "reason": reason});
        let (status, body) = self.post("/v1/presence/hold", &body, true)?;
        self.decode(status, &body, PRESENCE_RESULT_SCHEMA)
    }

    /// Release this client's presence hold.
    pub fn presence_release(&self) -> Result<PresenceResult> {
        let (status, body) = self.post("/v1/presence/release", &serde_json::json!({}), true)?;
        self.decode(status, &body, PRESENCE_RESULT_SCHEMA)
    }

    /// Temporarily allow runs regardless of desktop activity.
    ///
    /// A live client presence hold prevents the override.
    pub fn presence_allow(&self, ttl_s: u64) -> Result<PresenceResult> {
        if !PRESENCE_ALLOW_TTL_S.contains(&ttl_s) {
            return Err(Error::usage(format!(
                "presence allow duration must be {}-{} whole seconds",
                PRESENCE_ALLOW_TTL_S.start(),
                PRESENCE_ALLOW_TTL_S.end()
            )));
        }
        let (status, body) = self.post(
            "/v1/presence/allow",
            &serde_json::json!({ "ttl_s": ttl_s }),
            true,
        )?;
        self.decode(status, &body, PRESENCE_RESULT_SCHEMA)
    }

    /// Clear the manual override and resume automatic presence reporting.
    pub fn presence_auto(&self) -> Result<PresenceResult> {
        let (status, body) = self.post("/v1/presence/auto", &serde_json::json!({}), true)?;
        self.decode(status, &body, PRESENCE_RESULT_SCHEMA)
    }

    /// `POST /v1/power`.
    pub fn power(&self, action: PowerActionKind, delay_s: u32) -> Result<PowerResult> {
        if delay_s > MAX_POWER_DELAY_S {
            return Err(Error::usage(format!(
                "delay must be 0-{MAX_POWER_DELAY_S} seconds, not {delay_s}"
            )));
        }
        let (status, body) = self.post(POWER_PATH, &PowerRequest::new(action, delay_s), true)?;
        self.decode(status, &body, POWER_RESULT_SCHEMA)
    }

    /// `POST /v1/power/cancel`.
    pub fn cancel(&self) -> Result<CancelResult> {
        let (status, body) = self.post(CANCEL_PATH, &Cancel::default(), true)?;
        self.decode(status, &body, CANCEL_RESULT_SCHEMA)
    }

    /// Start v2 pairing, revealing the client's key only after receiving the
    /// daemon's key. Show the returned code and wait for operator approval.
    /// After approval, verify signed state with the derived key before saving it.
    pub fn begin_pairing(
        &self,
        client_name: &str,
    ) -> Result<(PairResponse, crate::DerivedPairing)> {
        let keys = crate::KeyPair::generate()?;
        let commit = crate::PairCommit {
            schema: crate::PAIR_COMMIT_SCHEMA.to_owned(),
            client_name: client_name.to_owned(),
            commitment: crate::pairing_commitment(&keys.public_key_bytes()),
        };
        let (status, body) = self.post(PAIR_PATH, &commit, false)?;
        let started: PairResponse =
            self.decode(status, &body, crate::PAIR_COMMIT_RESPONSE_SCHEMA)?;
        validate_path_segment(&started.request_id, "request_id")?;
        let daemon_key = crate::parse_public_key(&started.public_key)?;
        let derived = keys.derive_v2(&daemon_key, crate::PairRole::Client)?;
        let reveal = crate::PairReveal {
            schema: crate::PAIR_REVEAL_SCHEMA.to_owned(),
            public_key: keys.public_key_hex(),
        };
        let (status, body) = self.post(
            &format!("{PAIR_PATH}/{}/reveal", started.request_id),
            &reveal,
            false,
        )?;
        let revealed: PairStatusResponse = self.decode(status, &body, PAIR_STATUS_SCHEMA)?;
        if revealed.request_id != started.request_id {
            return Err(Error::refused(
                "daemon answered the reveal with a different pairing request ID",
            ));
        }
        Ok((started, derived))
    }

    /// Start legacy v1 pairing. New clients should use [Self::begin_pairing].
    pub fn start_pair(&self, client_name: &str, public_key_hex: &str) -> Result<PairResponse> {
        let (status, body) = self.post(
            PAIR_PATH,
            &PairRequest::new(client_name, public_key_hex),
            false,
        )?;
        self.decode(status, &body, PAIR_RESPONSE_SCHEMA)
    }

    /// `GET /v1/pair/<request_id>` (unauthenticated).
    pub fn pair_status(&self, request_id: &str) -> Result<PairStatusResponse> {
        validate_path_segment(request_id, "request_id")?;
        let (status, body) = self.get(&format!("{PAIR_PATH}/{request_id}"), false)?;
        let response: PairStatusResponse = self.decode(status, &body, PAIR_STATUS_SCHEMA)?;
        if response.request_id != request_id {
            return Err(Error::refused(
                "daemon answered with a different pairing request ID",
            ));
        }
        Ok(response)
    }

    /// `GET /v1/pair/pending` (signed, or on the control socket).
    pub fn pending_pairs(&self) -> Result<PendingPairList> {
        let (status, body) = self.get(PAIR_PENDING_PATH, true)?;
        self.decode(status, &body, PAIR_PENDING_SCHEMA)
    }

    /// `POST /v1/pair/<request_id>/approve` (signed, or on the control socket).
    pub fn approve_pair(&self, request_id: &str) -> Result<PairApproved> {
        validate_path_segment(request_id, "request_id")?;
        let (status, body) = self.post(
            &format!("{PAIR_PATH}/{request_id}/approve"),
            &PairDecision::default(),
            true,
        )?;
        self.decode(status, &body, PAIR_APPROVED_SCHEMA)
    }

    /// `POST /v1/pair/<request_id>/deny` (signed, or on the control socket).
    pub fn deny_pair(&self, request_id: &str) -> Result<PairDenied> {
        validate_path_segment(request_id, "request_id")?;
        let (status, body) = self.post(
            &format!("{PAIR_PATH}/{request_id}/deny"),
            &PairDecision::default(),
            true,
        )?;
        self.decode(status, &body, PAIR_DENIED_SCHEMA)
    }

    /// `GET /v1/clients` (signed).
    pub fn clients(&self) -> Result<ClientList> {
        let (status, body) = self.get(CLIENTS_PATH, true)?;
        self.decode(status, &body, CLIENTS_SCHEMA)
    }

    /// `DELETE /v1/clients/<client_id>` (signed).
    pub fn revoke_client(&self, client_id: &str) -> Result<ClientRevoked> {
        validate_path_segment(client_id, "client_id")?;
        let (status, body) = self.delete(&format!("{CLIENTS_PATH}/{client_id}"))?;
        self.decode(status, &body, CLIENT_REVOKED_SCHEMA)
    }

    pub(crate) fn service_get<T: DeserializeOwned>(&self, path: &str, schema: &str) -> Result<T> {
        let (status, body) = self.get(path, true)?;
        self.decode(status, &body, schema)
    }

    pub(crate) fn service_post<T: DeserializeOwned>(
        &self,
        path: &str,
        document: &impl Serialize,
        schema: &str,
    ) -> Result<T> {
        let (status, body) = self.post(path, document, true)?;
        self.decode(status, &body, schema)
    }

    pub(crate) fn service_log_stream(&self, path: &str) -> Result<impl Read + use<>> {
        let (response, mac) = self.run_response(&format!("{path}?mac=1"), None, None)?;
        let authenticated =
            self.verify_response(&response, mac.as_ref(), "service-logs/framed", b"")?;
        let body = response.into_body().into_reader();
        Ok(logs::LogReader::new(body, mac.filter(|_| authenticated)))
    }

    pub(crate) fn run_post<T: DeserializeOwned>(
        &self,
        verb: &str,
        document: &impl Serialize,
        schema: &str,
    ) -> Result<T> {
        let timeout = if verb == "upload" {
            Some(UPLOAD_TIMEOUT)
        } else {
            short_request_timeout(&self.base)
        };
        let path = format!("{RUNS_PATH}/{verb}");
        let request = self
            .agent
            .post(&self.url(&path))
            .config()
            .timeout_global(timeout)
            .proxy(None)
            .max_redirects(0)
            .build();
        let (status, body) = self.send_post(request, &path, document, true)?;
        self.decode(status, &body, schema)
    }

    pub(crate) fn run_start(
        &self,
        document: &impl Serialize,
    ) -> Result<(crate::RunStartResponse, bool)> {
        let path = format!("{RUNS_PATH}/start");
        let request = self
            .agent
            .post(&self.url(&path))
            .config()
            .timeout_global(short_request_timeout(&self.base))
            .proxy(None)
            .max_redirects(0)
            .build();
        let (status, body, keepalive) =
            self.send_post_with_keepalive(request, &path, document, true)?;
        Ok((
            self.decode(status, &body, crate::RUN_START_RESPONSE_SCHEMA)?,
            keepalive,
        ))
    }

    pub(crate) fn run_upload_source(
        &self,
        length: u64,
        sha256: &str,
        body: &mut dyn Read,
    ) -> Result<crate::RunUploadResponse> {
        let path = crate::source_upload::PATH;
        let request = self
            .agent
            .post(&self.url(path))
            .config()
            .timeout_global(Some(SOURCE_UPLOAD_TIMEOUT))
            .proxy(None)
            .max_redirects(0)
            .build()
            .header("content-type", "application/octet-stream")
            .header("content-length", length.to_string())
            .header(crate::source_upload::SHA256_HEADER, sha256);
        let (request, mac) = self.apply_auth_digest(request, "POST", path, sha256)?;
        let response = request
            .send(ureq::SendBody::from_reader(body))
            .map_err(|error| self.unreachable(error))?;
        let json = self.read_json(response, mac.as_ref(), None)?;
        self.decode(json.status, &json.body, crate::RUN_UPLOAD_RESPONSE_SCHEMA)
    }

    pub(crate) fn run_get<T: DeserializeOwned>(&self, path: &str, schema: &str) -> Result<T> {
        self.run_get_with_timeout(path, schema, UPLOAD_TIMEOUT)
    }

    pub(crate) fn run_get_with_timeout<T: DeserializeOwned>(
        &self,
        path: &str,
        schema: &str,
        timeout: Duration,
    ) -> Result<T> {
        let (response, mac) = self.run_response(path, Some(timeout), None)?;
        // A retained log can exceed ureq's default 10 MiB convenience limit.
        let json = self.read_json(response, mac.as_ref(), Some(u64::MAX))?;
        self.decode(json.status, &json.body, schema)
    }

    pub(crate) fn run_stream(
        &self,
        path: &str,
        timeout: Duration,
        idle_timeout: Option<Duration>,
        on_event: &mut dyn FnMut(crate::RunStreamEvent) -> Result<bool>,
    ) -> Result<()> {
        let (response, mac) = self.run_response(path, Some(timeout), idle_timeout)?;
        let status = response.status().as_u16();
        let authenticated = self.verify_response(&response, mac.as_ref(), "run-stream", b"")?;
        let mac = mac.as_ref().filter(|_| authenticated);
        let mut next_seq = 1;
        let mut reader = BufReader::new(response.into_body().into_reader());
        let mut line = String::new();
        loop {
            line.clear();
            let count = reader.read_line(&mut line).map_err(|error| {
                Error::after_response(
                    ErrorKind::Unreachable,
                    format!("cannot read run stream from {}: {error}", self.base),
                )
            })?;
            if count == 0 {
                return Err(Error::after_response(
                    ErrorKind::Unreachable,
                    "run stream ended before Finished",
                ));
            }
            let event: crate::RunStreamEvent = if let Some(mac) = mac {
                let (body, tag) = line
                    .strip_suffix("\"}\n")
                    .and_then(|line| line.rsplit_once(r#","response_mac":""#))
                    .ok_or_else(|| self.invalid_response_mac())?;
                let body = format!("{body}}}");
                if !mac.verify(status, "run-event", body.as_bytes(), tag) {
                    return Err(self.invalid_response_mac());
                }
                let event: crate::RunStreamEvent =
                    self.decode(status, &body, crate::RUN_STREAM_EVENT_SCHEMA)?;
                if event.seq != next_seq {
                    return Err(self.invalid_response_mac());
                }
                next_seq += 1;
                event
            } else {
                self.decode(status, &line, crate::RUN_STREAM_EVENT_SCHEMA)?
            };
            if on_event(event)? {
                return Ok(());
            }
        }
    }

    /// Fetch a retained output as raw bytes. The body is read by the caller, so
    /// a large file is never held in memory here.
    pub(crate) fn run_get_file(&self, path: &str) -> Result<RunFile> {
        let (response, mac) = self.run_response(path, Some(OUTPUT_TIMEOUT), None)?;
        let length = header_text(&response, "content-length").and_then(|v| v.parse().ok());
        let sha256 = header_text(&response, RUN_OUTPUT_SHA256_HEADER);
        let (Some(length), Some(sha256)) = (length, sha256) else {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "daemon sent an output without its recorded size and digest",
            ));
        };
        let metadata = format!("{length}\n{sha256}");
        self.verify_response(&response, mac.as_ref(), "run-output", metadata.as_bytes())?;
        Ok(RunFile {
            length,
            sha256,
            body: Box::new(response.into_body().into_reader()),
        })
    }

    fn run_response(
        &self,
        path: &str,
        timeout: Option<Duration>,
        idle_timeout: Option<Duration>,
    ) -> Result<(HttpResponse, Option<ResponseMac>)> {
        let request = self
            .agent
            .get(&self.url(path))
            .config()
            .timeout_global(timeout)
            .timeout_recv_response(short_request_timeout(&self.base))
            .timeout_per_read(idle_timeout)
            .proxy(None)
            .max_redirects(0)
            .build();
        let (request, mac) = self.apply_auth(request, "GET", path, b"")?;
        let response = request.call().map_err(|error| self.unreachable(error))?;
        if !response.status().is_success() {
            let json = self.read_json(response, mac.as_ref(), None)?;
            return Err(self.refusal(json.status, &json.body));
        }
        Ok((response, mac))
    }

    fn apply_auth<B>(
        &self,
        request: ureq::RequestBuilder<B>,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<(ureq::RequestBuilder<B>, Option<ResponseMac>)> {
        if self.key.is_none() {
            return Ok((request, None));
        }
        self.apply_auth_digest(
            request,
            method,
            path,
            &crate::auth::hex(&Sha256::digest(body)),
        )
    }

    fn apply_auth_digest<B>(
        &self,
        mut request: ureq::RequestBuilder<B>,
        method: &str,
        path: &str,
        sha256: &str,
    ) -> Result<(ureq::RequestBuilder<B>, Option<ResponseMac>)> {
        if let (Some(key), Some(auth)) = (&self.key, self.auth_headers(method, path, sha256)?) {
            if let Some(client_id) = auth.client_id {
                request = request.header(crate::auth::CLIENT_ID, client_id);
            }
            request = request
                .header(crate::auth::TIMESTAMP, &auth.timestamp)
                .header(crate::auth::NONCE, &auth.nonce)
                .header(crate::auth::SIGNATURE, &auth.signature);
            return Ok((request, Some(ResponseMac::new(key, &auth.signature))));
        }
        Ok((request, None))
    }

    fn get(&self, path: &str, sign: bool) -> Result<(u16, String)> {
        let json = self.get_json(path, sign)?;
        Ok((json.status, json.body))
    }

    fn get_json(&self, path: &str, sign: bool) -> Result<JsonResponse> {
        #[cfg(unix)]
        if let Some(socket) = &self.socket {
            let (status, body) = self.exchange(socket, "GET", path, "")?;
            return Ok(JsonResponse {
                status,
                body,
                authenticated: false,
                keepalive: false,
            });
        }
        let request = self.ordinary_request(self.agent.get(&self.url(path)));
        let (request, mac) = if sign {
            self.apply_auth(request, "GET", path, b"")?
        } else {
            (request, None)
        };
        let response = request.call().map_err(|error| self.unreachable(error))?;
        self.read_json(response, mac.as_ref(), None)
    }

    fn post(&self, path: &str, document: &impl Serialize, sign: bool) -> Result<(u16, String)> {
        #[cfg(unix)]
        if let Some(socket) = &self.socket {
            let body = serde_json::to_string(document).map_err(|error| {
                Error::new(
                    ErrorKind::UnknownState,
                    format!("cannot encode request: {error}"),
                )
            })?;
            return self.exchange(socket, "POST", path, &body);
        }
        let request = self.ordinary_request(self.agent.post(&self.url(path)));
        self.send_post(request, path, document, sign)
    }

    fn ordinary_request<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        #[cfg(feature = "testing")]
        if short_request_timeout(&self.base).is_none() {
            return request.config().timeout_global(None).build();
        }
        request
    }

    fn send_post(
        &self,
        request: ureq::RequestBuilder<ureq::typestate::WithBody>,
        path: &str,
        document: &impl Serialize,
        sign: bool,
    ) -> Result<(u16, String)> {
        let (status, body, _) = self.send_post_with_keepalive(request, path, document, sign)?;
        Ok((status, body))
    }

    fn send_post_with_keepalive(
        &self,
        request: ureq::RequestBuilder<ureq::typestate::WithBody>,
        path: &str,
        document: &impl Serialize,
        sign: bool,
    ) -> Result<(u16, String, bool)> {
        let encoded = serde_json::to_string(document).map_err(|error| {
            Error::new(
                ErrorKind::UnknownState,
                format!("cannot encode request: {error}"),
            )
        })?;
        let mut request = request.header("content-type", "application/json");
        // `barged` verifies this digest's MAC before it reads an upload.
        if path == UPLOAD_PATH {
            request = request.header(
                crate::source_upload::SHA256_HEADER,
                crate::auth::hex(&Sha256::digest(encoded.as_bytes())),
            );
        }
        let (request, mac) = if sign {
            self.apply_auth(request, "POST", path, encoded.as_bytes())?
        } else {
            (request, None)
        };
        let response = request
            .send(encoded.as_str())
            .map_err(|error| self.unreachable(error))?;
        let json = self.read_json(response, mac.as_ref(), None)?;
        Ok((json.status, json.body, json.keepalive))
    }

    fn delete(&self, path: &str) -> Result<(u16, String)> {
        let request = self.ordinary_request(self.agent.delete(&self.url(path)));
        let (request, mac) = self.apply_auth(request, "DELETE", path, b"")?;
        let response = request.call().map_err(|error| self.unreachable(error))?;
        let json = self.read_json(response, mac.as_ref(), None)?;
        Ok((json.status, json.body))
    }

    fn read_json(
        &self,
        mut response: HttpResponse,
        mac: Option<&ResponseMac>,
        limit: Option<u64>,
    ) -> Result<JsonResponse> {
        let status = response.status().as_u16();
        let keepalive = response
            .headers()
            .get(crate::RUN_KEEPALIVE_HEADER)
            .is_some_and(|value| value == "15");
        let result = if let Some(limit) = limit {
            response
                .body_mut()
                .with_config()
                .limit(limit)
                .read_to_string()
        } else {
            response.body_mut().read_to_string()
        };
        let body = result.map_err(|error| self.response_body_error(status, error))?;
        let kind = if keepalive { "json/15" } else { "json" };
        let authenticated = self.verify_response(&response, mac, kind, body.as_bytes())?;
        Ok(JsonResponse {
            status,
            body,
            authenticated,
            keepalive,
        })
    }

    fn verify_response(
        &self,
        response: &HttpResponse,
        mac: Option<&ResponseMac>,
        kind: &str,
        body: &[u8],
    ) -> Result<bool> {
        self.verify_response_tag(
            mac,
            response.status().as_u16(),
            kind,
            body,
            response
                .headers()
                .get(auth::RESPONSE_SIGNATURE)
                .map(|tag| tag.to_str().unwrap_or_default()),
        )
    }

    fn verify_response_tag(
        &self,
        mac: Option<&ResponseMac>,
        status: u16,
        kind: &str,
        body: &[u8],
        tag: Option<&str>,
    ) -> Result<bool> {
        if let (Some(mac), Some(tag)) = (mac, tag) {
            if !mac.verify(status, kind, body, tag) {
                return Err(self.invalid_response_mac());
            }
            self.require_response_mac.store(true, Ordering::Relaxed);
            return Ok(true);
        }
        if tag.is_some()
            || (mac.is_some()
                && (self.expected_identity.is_some()
                    || self.require_response_mac.load(Ordering::Relaxed)))
        {
            return Err(self.invalid_response_mac());
        }
        Ok(false)
    }

    fn invalid_response_mac(&self) -> Error {
        Error::after_response(
            ErrorKind::UnknownState,
            format!(
                "missing or invalid daemon response authentication from {}",
                self.base
            ),
        )
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn response_body_error(&self, status: u16, error: impl std::fmt::Display) -> Error {
        if !(200..300).contains(&status) {
            return self.refusal(status, &format!("response body could not be read: {error}"));
        }
        Error::after_response(
            ErrorKind::Unreachable,
            format!(
                "cannot read HTTP {status} response from {}: {error}",
                self.base
            ),
        )
    }

    /// A successful answer is decoded into its document only when the
    /// document's `schema` is the one this client knows: a later version with
    /// the same fields must be refused, not acted on as the known version
    /// (docs/knowledge/contracts/consumption.md).
    fn decode<T: DeserializeOwned>(&self, status: u16, body: &str, expected: &str) -> Result<T> {
        if !(200..300).contains(&status) {
            return Err(self.refusal(status, body));
        }
        let value: serde_json::Value = serde_json::from_str(body).map_err(|error| {
            Error::new(
                ErrorKind::UnknownState,
                format!(
                    "barged at {} answered HTTP {status} with a document that is not valid JSON: {error}",
                    self.base
                ),
            )
        })?;
        let actual = value
            .get("schema")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if actual != expected {
            return Err(Error::new(
                ErrorKind::UnknownState,
                format!(
                    "barged at {} answered with schema {actual:?}, not {expected}",
                    self.base
                ),
            ));
        }
        serde_json::from_value(value).map_err(|error| {
            Error::new(
                ErrorKind::UnknownState,
                format!(
                    "barged at {} answered with a malformed {expected}: {error}",
                    self.base
                ),
            )
        })
    }

    /// The daemon answered, and refused. Its error document names why.
    fn refusal(&self, status: u16, body: &str) -> Error {
        let detail = serde_json::from_str::<DaemonError>(body)
            .map(|document| document.message)
            .unwrap_or_else(|_| body.trim().to_string());
        let detail = if detail.is_empty() {
            "no detail".to_string()
        } else {
            detail
        };
        let kind = match status {
            400 | 401 | 403 | 405 | 409 | 413 | 501 => ErrorKind::Refused,
            404 => ErrorKind::NotFound,
            _ => ErrorKind::Io,
        };
        Error::new(
            kind,
            format!("barged at {} refused (HTTP {status}): {detail}", self.base),
        )
    }

    /// A transport failure. Only a failure to make the connection is marked as
    /// not sent: after the request went out, a retry could repeat an action.
    fn unreachable(&self, error: ureq::Error) -> Error {
        let message = format!("barged at {} is unreachable: {error}", self.base);
        if connection_stage(&error) {
            Error::unsent(message)
        } else {
            Error::new(ErrorKind::Unreachable, message)
        }
    }
}

/// Whether a transport error happened while opening the connection.
/// A retained output as `barged` sends it: its recorded size and digest, and
/// the bytes to read.
pub(crate) struct RunFile {
    pub(crate) length: u64,
    pub(crate) sha256: String,
    pub(crate) body: Box<dyn Read>,
}

fn header_text(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)?
        .to_str()
        .ok()
        .map(str::to_owned)
}

fn connection_stage(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Timeout(Timeout::Connect | Timeout::Resolve)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(io) => {
            matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::AddrNotAvailable
            ) || is_host_down(io)
        }
        _ => false,
    }
}

/// `EHOSTDOWN` has no `std::io::ErrorKind` on Unix and remains `Uncategorized`.
#[cfg(unix)]
fn is_host_down(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::EHOSTDOWN)
}

#[cfg(not(unix))]
fn is_host_down(_error: &std::io::Error) -> bool {
    false
}

pub(crate) fn validate_path_segment(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::usage(format!(
            "{label} must be a non-empty alphanumeric, '-' or '_' identifier"
        )));
    }
    Ok(())
}

fn bracket_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// How a human path confirms a power action that needs it.
pub trait Confirmation {
    /// Ask, and report whether the action may go ahead.
    fn confirm(&self, action: PowerActionKind, machine: &str, delay_s: u32) -> bool;
}

impl<F> Confirmation for F
where
    F: Fn(PowerActionKind, &str, u32) -> bool,
{
    fn confirm(&self, action: PowerActionKind, machine: &str, delay_s: u32) -> bool {
        self(action, machine, delay_s)
    }
}

/// `--yes`: the confirmation was given on the command line.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AssumeYes;

impl Confirmation for AssumeYes {
    fn confirm(&self, _action: PowerActionKind, _machine: &str, _delay_s: u32) -> bool {
        true
    }
}

/// Whether the action needs explicit confirmation (sleep does not).
pub fn needs_confirmation(action: PowerActionKind) -> bool {
    matches!(
        action,
        PowerActionKind::Restart | PowerActionKind::Shutdown | PowerActionKind::Unknown
    )
}

/// Confirm a restart or shutdown, then send the request.
///
/// This lives beside the client so every caller — the CLI now, the UI later —
/// applies the same rule, and so a declined confirmation sends nothing.
pub fn request_power(
    client: &DaemonClient,
    machine: &str,
    action: PowerActionKind,
    delay_s: u32,
    confirmation: &impl Confirmation,
) -> Result<PowerResult> {
    confirm_power(machine, action, delay_s, confirmation)?;
    client.power(action, delay_s)
}

/// The checks every power request passes before anything is sent: the delay is
/// in range, and a restart or shutdown was confirmed.
pub(crate) fn confirm_power(
    machine: &str,
    action: PowerActionKind,
    delay_s: u32,
    confirmation: &impl Confirmation,
) -> Result<()> {
    if delay_s > MAX_POWER_DELAY_S {
        return Err(Error::usage(format!(
            "delay must be 0-{MAX_POWER_DELAY_S} seconds, not {delay_s}"
        )));
    }
    if needs_confirmation(action) && !confirmation.confirm(action, machine, delay_s) {
        return Err(Error::refused(format!(
            "{} of {machine} was not confirmed",
            action.as_str()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use crate::{POWER_REQUEST_SCHEMA, STATE_SCHEMA};

    #[cfg(feature = "testing")]
    #[test]
    fn loopback_completion_applies_only_to_the_scoped_listener() {
        let base = "http://127.0.0.1:1234";
        let other = "http://127.0.0.1:5678";
        assert_eq!(short_request_timeout(base), Some(TIMEOUT));
        with_loopback_completion("127.0.0.1:1234".parse().unwrap(), || {
            assert_eq!(short_request_timeout(base), None);
            assert_eq!(short_request_timeout(other), Some(TIMEOUT));
        });
        assert_eq!(short_request_timeout(base), Some(TIMEOUT));
    }

    #[test]
    fn start_receipt_advertises_keepalive_only_when_header_is_present() {
        for advertised in [true, false] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                read_http_request(&mut stream).unwrap();
                let body = serde_json::to_string(&crate::RunStartResponse::new("run-1")).unwrap();
                let header = if advertised {
                    "x-barge-run-keepalive: 15\r\n"
                } else {
                    ""
                };
                write!(stream, "HTTP/1.1 202 Accepted\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let (response, keepalive) = DaemonClient::at(format!("http://{address}"))
                .run_start(&serde_json::json!({}))
                .unwrap();
            assert_eq!(response, crate::RunStartResponse::new("run-1"));
            assert_eq!(keepalive, advertised);
            server.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_down_errno_is_a_connection_failure() {
        let error = ureq::Error::Io(std::io::Error::from_raw_os_error(libc::EHOSTDOWN));
        assert!(connection_stage(&error));
    }

    fn read_http_request(stream: &mut impl Read) -> std::io::Result<Vec<u8>> {
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            request.push(byte[0]);
        }
        let headers = String::from_utf8_lossy(&request);
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let body_start = request.len();
        request.resize(body_start + length, 0);
        stream.read_exact(&mut request[body_start..])?;
        Ok(request)
    }

    /// One canned HTTP response, served to one request on loopback.
    fn stub(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let request = read_request(&mut stream);
                record.lock().unwrap().push(request);
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}"), seen)
    }

    /// Serve one response with `headers` and `body`, returning its base URL.
    fn serve_output(headers: String, body: Vec<u8>) -> String {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = read_request(&mut stream);
                let head = format!("HTTP/1.1 200 OK\r\n{headers}connection: close\r\n\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn an_output_fetch_reports_its_recorded_size_and_digest_and_streams_the_body() {
        use sha2::Digest;
        let body = b"binary bytes\0".repeat(1000);
        let digest = format!("sha256:{}", crate::auth::hex(&sha2::Sha256::digest(&body)));
        let headers = format!(
            "content-length: {}\r\n{RUN_OUTPUT_SHA256_HEADER}: {digest}\r\n",
            body.len()
        );
        let base = serve_output(headers, body.clone());
        let mut file = DaemonClient::at(base)
            .run_get_file("/v1/runs/outputs/run-1/0")
            .unwrap();
        assert_eq!(file.length, body.len() as u64);
        assert_eq!(file.sha256, digest);
        let mut received = Vec::new();
        file.body.read_to_end(&mut received).unwrap();
        assert_eq!(received, body);
    }

    #[test]
    fn an_output_without_its_recorded_size_or_digest_is_refused() {
        let base = serve_output("content-length: 3\r\n".to_owned(), b"abc".to_vec());
        let error = DaemonClient::at(base)
            .run_get_file("/v1/runs/outputs/run-1/0")
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::UnknownState);
    }

    fn read_request(stream: &mut TcpStream) -> String {
        String::from_utf8(read_http_request(stream).unwrap()).unwrap()
    }

    fn state_document() -> &'static str {
        r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"pending":{"action":"sleep","deadline_unix_ms":15042,"future_pending":true},"machine_id":"mid-1","mac":"00:11:22:33:44:ff","broadcast":"192.0.2.255","load":{"mem_available_bytes":1048576,"future_metric":1},"future_state":true}"#
    }

    #[test]
    fn checks_signed_state_and_rejects_tampering_replay_and_downgrade() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let key = [7; 32];
        let server = thread::spawn(move || {
            let mut previous = String::new();
            for step in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let signature = request
                    .lines()
                    .find_map(|line| line.strip_prefix("x-barge-signature: "))
                    .unwrap();
                let mac = ResponseMac::new(&key, signature);
                let tag = mac.sign(200, "json", state_document().as_bytes()).unwrap();
                let body = if step == 1 {
                    state_document().replace("mid-1", "mid-2")
                } else {
                    state_document().to_owned()
                };
                let header = match step {
                    2 => format!("{}: {previous}\r\n", auth::RESPONSE_SIGNATURE),
                    3 => String::new(),
                    _ => format!("{}: {tag}\r\n", auth::RESPONSE_SIGNATURE),
                };
                previous = tag;
                write!(stream, "HTTP/1.1 200 OK\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let client = DaemonClient::at(format!("http://{address}")).with_key(key.to_vec());
        assert!(client.state().unwrap().is_authenticated());
        for _ in 0..3 {
            let error = client.state().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnknownState);
            assert!(error.message().contains("daemon response authentication"));
        }
        server.join().unwrap();
    }

    #[test]
    fn signed_run_stream_refuses_changed_or_out_of_order_events_before_delivery() {
        use crate::{RunStreamEvent, RunStreamEventKind};
        use barge::run::RunStage;

        for (seq, tamper) in [(1, false), (1, true), (2, false)] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let key = [7; 32];
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let signature = request
                    .lines()
                    .find_map(|line| line.strip_prefix("x-barge-signature: "))
                    .unwrap();
                let mac = ResponseMac::new(&key, signature);
                let tag = mac.sign(200, "run-stream", b"").unwrap();
                let start = format!(
                    "HTTP/1.1 200 OK\r\n{}: {tag}\r\nConnection: close\r\n\r\n",
                    auth::RESPONSE_SIGNATURE
                );
                stream.write_all(start.as_bytes()).unwrap();
                let event = RunStreamEvent::new(
                    seq,
                    42,
                    RunStreamEventKind::Stage {
                        stage: RunStage::Running,
                    },
                );
                let mut body = serde_json::to_string(&event).unwrap();
                let tag = mac.sign(200, "run-event", body.as_bytes()).unwrap();
                if tamper {
                    body = body.replace("running", "syncing");
                }
                body.pop();
                writeln!(stream, r#"{body},"response_mac":"{tag}"}}"#).unwrap();
            });
            let client = DaemonClient::at(format!("http://{address}")).with_key(key.to_vec());
            let mut called = false;
            let result = client.run_stream("/v1/runs/run-1/stream", TIMEOUT, None, &mut |_| {
                called = true;
                Ok(true)
            });
            assert_eq!(called, seq == 1 && !tamper);
            assert_eq!(result.is_ok(), called);
            if let Err(error) = result {
                assert!(error.message().contains("daemon response authentication"));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn state_request_round_trips_the_document() {
        let (base, seen) = stub(200, state_document());
        let state = DaemonClient::at(base).state().unwrap();
        assert_eq!(state.schema, STATE_SCHEMA);
        assert_eq!(state.observed_at_unix_ms, 42);
        assert_eq!(state.machine_id, "mid-1");
        assert_eq!(state.mac.as_deref(), Some("00:11:22:33:44:ff"));
        assert_eq!(
            state.broadcast,
            Some(std::net::Ipv4Addr::new(192, 0, 2, 255))
        );
        assert_eq!(
            state.pending,
            Some(crate::Pending {
                action: PowerActionKind::Sleep,
                deadline_unix_ms: 15042
            })
        );
        assert_eq!(
            state.load.unwrap().user_active_source,
            crate::UserActivitySource::Unknown
        );
        let requests = seen.lock().unwrap();
        assert!(requests[0].starts_with("GET /v1/state "), "{}", requests[0]);
    }

    #[test]
    fn response_documents_ignore_unknown_fields_but_requests_remain_strict() {
        let have: crate::RunHaveResponse = serde_json::from_str(
            r#"{"schema":"barge.run-have-response/1","repo":"repo","have":[],"future":true}"#,
        )
        .unwrap();
        assert!(have.have.is_empty());

        let event: crate::RunStreamEvent = serde_json::from_str(
            r#"{"schema":"barge.run-stream-event/1","seq":1,"timestamp_unix_ms":2,"event":{"kind":"stage","stage":"running","future":true},"future":true}"#,
        )
        .unwrap();
        assert_eq!(event.seq, 1);

        let log: crate::RunLogResponse = serde_json::from_str(
            r#"{"schema":"barge.run-log/1","log":{"digest":"sha256:abc","location":"/log","future":true},"content_base64":"","future":true}"#,
        )
        .unwrap();
        assert_eq!(log.log.location, "/log");

        let request =
            r#"{"schema":"barge.power-request/1","action":"sleep","delay_s":15,"future":true}"#;
        assert!(serde_json::from_str::<PowerRequest>(request).is_err());
    }

    #[test]
    fn lan_client_sends_authentication_headers_with_client_id() {
        let (base, seen) = stub(200, state_document());
        DaemonClient::at(base)
            .with_client_key("cid-1", vec![7; 32])
            .state()
            .unwrap();
        let request = seen.lock().unwrap()[0].to_lowercase();
        for header in [
            crate::auth::CLIENT_ID,
            crate::auth::TIMESTAMP,
            crate::auth::NONCE,
            crate::auth::SIGNATURE,
        ] {
            assert!(request.contains(&format!("{header}: ")), "{request}");
        }
        assert!(request.contains("x-barge-client-id: cid-1"), "{request}");
    }

    #[test]
    fn power_request_carries_the_schema_action_and_delay() {
        let (base, seen) = stub(
            202,
            r#"{"schema":"barge.power-result/1","action":"restart","deadline_unix_ms":15000}"#,
        );
        let result = DaemonClient::at(base)
            .power(PowerActionKind::Restart, 15)
            .unwrap();
        assert_eq!(result.action, PowerActionKind::Restart);
        assert_eq!(result.deadline_unix_ms, 15000);
        let requests = seen.lock().unwrap();
        let request = &requests[0];
        assert!(request.starts_with("POST /v1/power "), "{request}");
        let body = request.split("\r\n\r\n").nth(1).unwrap();
        let document: crate::PowerRequest = serde_json::from_str(body).unwrap();
        assert_eq!(document.schema, POWER_REQUEST_SCHEMA);
        assert_eq!(document.action, PowerActionKind::Restart);
        assert_eq!(document.delay_s, 15);
    }

    #[test]
    fn refusals_and_conflicts_are_explained_and_typed() {
        let (base, _) = stub(
            409,
            r#"{"schema":"barge.daemon-error/1","error":"pending","message":"a sleep is already pending until 15000"}"#,
        );
        let error = DaemonClient::at(base)
            .power(PowerActionKind::Sleep, 15)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Refused);
        assert!(error.message().contains("already pending"), "{}", error);

        let (base, _) = stub(
            403,
            r#"{"schema":"barge.daemon-error/1","error":"not_authorized","message":"node \"intruder\" is not on the allowlist"}"#,
        );
        assert_eq!(
            DaemonClient::at(base).state().unwrap_err().kind(),
            ErrorKind::Refused
        );
    }

    #[test]
    fn power_on_a_build_without_a_backend_is_refused_as_unsupported() {
        let (base, _) = stub(
            501,
            r#"{"schema":"barge.daemon-error/1","error":"unsupported","message":"this build has no power backend for macos"}"#,
        );
        let error = DaemonClient::at(base)
            .power(PowerActionKind::Sleep, 0)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Refused);
        assert!(error.message().contains("no power backend"), "{error}");
    }

    #[test]
    fn an_unreachable_daemon_is_reported_as_unreachable_not_asleep() {
        // A bound-then-dropped listener leaves a port nothing answers on.
        let address = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap();
        let client = DaemonClient::at(format!("http://{address}"));
        let error = client.state().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unreachable);
        assert!(error.message().contains("is unreachable"), "{}", error);
        assert!(
            !error.message().to_lowercase().contains("asleep"),
            "{error}"
        );
    }

    #[test]
    fn a_declined_confirmation_sends_nothing_and_a_given_one_sends() {
        let declined = |_: PowerActionKind, _: &str, _: u32| false;
        // Nothing answers on port 1, so any request would be Unreachable: a
        // refusal proves the confirmation decided before the network did.
        let client = DaemonClient::at("http://127.0.0.1:1");
        let error = request_power(
            &client,
            "living-room",
            PowerActionKind::Shutdown,
            15,
            &declined,
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Refused);
        assert!(error.message().contains("was not confirmed"), "{error}");

        let (base, seen) = stub(
            202,
            r#"{"schema":"barge.power-result/1","action":"shutdown","deadline_unix_ms":15000}"#,
        );
        let given = |action: PowerActionKind, machine: &str, delay_s: u32| {
            assert_eq!(action, PowerActionKind::Shutdown);
            assert_eq!(machine, "living-room");
            assert_eq!(delay_s, 15);
            true
        };
        let result = request_power(
            &DaemonClient::at(base),
            "living-room",
            PowerActionKind::Shutdown,
            15,
            &given,
        )
        .unwrap();
        assert_eq!(result.action, PowerActionKind::Shutdown);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_response_with_an_unknown_schema_is_refused_not_acted_on() {
        // Same fields, later version: the contract says refuse, not assume.
        let (base, _) = stub(
            200,
            r#"{"schema":"barge.machine-state/3","power":"awake","observed_at_unix_ms":42,"machine_id":"m"}"#,
        );
        let error = DaemonClient::at(base).state().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownState);
        assert!(error.message().contains("barge.machine-state/3"), "{error}");
        assert!(error.message().contains(STATE_SCHEMA), "{error}");

        let (base, _) = stub(
            202,
            r#"{"schema":"barge.power-result/2","action":"sleep","deadline_unix_ms":0}"#,
        );
        assert_eq!(
            DaemonClient::at(base)
                .power(PowerActionKind::Sleep, 0)
                .unwrap_err()
                .kind(),
            ErrorKind::UnknownState
        );

        let (base, _) = stub(
            200,
            r#"{"schema":"barge.power-cancel-result/2","cancelled":true}"#,
        );
        assert_eq!(
            DaemonClient::at(base).cancel().unwrap_err().kind(),
            ErrorKind::UnknownState
        );

        // No schema at all is not the known schema either.
        let (base, _) = stub(200, r#"{"power":"awake","observed_at_unix_ms":42}"#);
        let error = DaemonClient::at(base).state().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownState);
        assert!(error.message().contains("\"\""), "{error}");
    }

    #[test]
    fn assume_yes_confirms_and_sleep_never_asks() {
        assert!(needs_confirmation(PowerActionKind::Restart));
        assert!(needs_confirmation(PowerActionKind::Shutdown));
        assert!(!needs_confirmation(PowerActionKind::Sleep));
        assert!(AssumeYes.confirm(PowerActionKind::Restart, "pc", 15));
    }

    #[test]
    fn machine_address_uses_the_tailnet_name_and_recorded_port() {
        let machine = crate::Machine::new("pc", "pc.local", "00:11:22:33:44:ff")
            .unwrap()
            .with_tailscale_name(Some("pc.tailnet.ts.net".to_string()))
            .with_daemon_port(9777)
            .unwrap();
        assert_eq!(
            DaemonClient::for_machine(&machine).base(),
            "http://pc.tailnet.ts.net:9777"
        );
        let v6 = machine
            .clone()
            .with_tailscale_name(Some("fd7a::1".to_string()));
        assert_eq!(
            DaemonClient::for_machine(&v6).base(),
            "http://[fd7a::1]:9777"
        );
    }
}
