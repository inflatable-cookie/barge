//! Machine registry reads, mDNS discovery, X25519 pairing, approvals, clients and daemon actions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use barge_machine::{
    local_hostname, pair_time_left, sanitize_machine_name, CancelResult, DaemonClient, Machine,
    MachineLink, PairStatus, Path, PowerActionKind, PresenceResult, Registry, UdpSender,
    DEFAULT_POWER_DELAY_S, DEFAULT_PRESENCE_ALLOW_TTL_S,
};
use serde::{Deserialize, Serialize};
use tauri::Emitter;

use crate::machine_state::LastAction;
use crate::machines::{
    self, now_ms, DiscoveredMachineView, MachineView, Observations, PairedClientView,
    PendingPairPrompt, PendingPairs,
};
use crate::notifications::{NoopNotifier, PairNotifier};
use crate::tray::MachinePoll;

#[derive(Default)]
pub struct MachineState(pub Arc<Mutex<Observations>>);

#[derive(Default)]
pub struct PendingPairState(pub Arc<Mutex<PendingPairs>>);

#[derive(Clone)]
pub struct ActivePairSession {
    address: String,
    port: u16,
    requested_name: Option<String>,
    machine_id: Option<String>,
    existing_name: Option<String>,
    key: [u8; 32],
    created_at: std::time::Instant,
}

/// Longer than a request lives, so the daemon's `expired` answer is still
/// polled for.
const PAIR_SESSION_TTL: std::time::Duration =
    std::time::Duration::from_millis(barge_machine::PAIR_TTL_MS + 60_000);

#[derive(Default)]
pub struct PairSessionState(pub Arc<Mutex<HashMap<String, ActivePairSession>>>);

pub struct NotifierState(pub Arc<dyn PairNotifier>);

impl Default for NotifierState {
    fn default() -> Self {
        Self(Arc::new(NoopNotifier))
    }
}

/// What the registry names, with the shared observations, without touching
/// the network. The tray's poll thread fills the same observations, so the
/// snapshot is usually current; a machine with no observation yet reads as
/// Checking. Opening the window only reads this local state.
#[tauri::command]
pub async fn machines_list(
    state: tauri::State<'_, MachineState>,
    poll: tauri::State<'_, MachinePoll>,
) -> Result<Vec<MachineView>, String> {
    let observations = Arc::clone(&state.0);
    let poll = poll.inner().clone();
    super::blocking(move || {
        machines::ensure_registered(&observations)?;
        if let Some(result) = poll.last_result() {
            result?;
        }
        snapshot(&observations)
    })
    .await
}

/// Wake the shared poller after a retry or completed change, then read the
/// resulting observations.
#[tauri::command]
pub async fn machines_refresh(
    state: tauri::State<'_, MachineState>,
    poll: tauri::State<'_, MachinePoll>,
) -> Result<Vec<MachineView>, String> {
    let observations = Arc::clone(&state.0);
    poll.refresh().await?;
    super::blocking(move || snapshot(&observations)).await
}

/// Browse `_barged._tcp` on the LAN, update moved addresses for registered
/// machines, and return unregistered machines found on the network.
#[tauri::command]
pub async fn machines_discover(
    state: tauri::State<'_, MachineState>,
) -> Result<Vec<DiscoveredMachineView>, String> {
    let observations = Arc::clone(&state.0);
    super::blocking(move || machines::discover(&observations)).await
}

/// The machines as they stand now: state is recomputed at the current time, so
/// a countdown or a timeout moves without waiting for the next poll.
pub fn snapshot(observations: &Mutex<Observations>) -> Result<Vec<MachineView>, String> {
    let mut views = observations
        .lock()
        .map(|observations| observations.snapshot(now_ms()))
        .map_err(|error| error.to_string())?;
    machines::enrich_from_account(&mut views);
    Ok(views)
}

#[derive(Deserialize)]
pub struct PairStartInput {
    pub address: String,
    pub port: u16,
    pub name: Option<String>,
    pub machine_id: Option<String>,
    pub existing_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PairStartView {
    pub request_id: String,
    pub code: String,
    pub expires_at_unix_ms: u64,
    pub machine_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PairPollView {
    pub status: &'static str,
    pub machine_name: String,
}

#[tauri::command]
pub async fn machines_pair_start(
    sessions: tauri::State<'_, PairSessionState>,
    input: PairStartInput,
) -> Result<PairStartView, String> {
    let sessions = Arc::clone(&sessions.0);
    super::blocking(move || pair_start_in(&sessions, input)).await
}

#[tauri::command]
pub async fn machines_pair_poll(
    sessions: tauri::State<'_, PairSessionState>,
    state: tauri::State<'_, MachineState>,
    request_id: String,
) -> Result<PairPollView, String> {
    let sessions = Arc::clone(&sessions.0);
    let observations = Arc::clone(&state.0);
    super::blocking(move || {
        let registry = Registry::discover().map_err(|error| error.to_string())?;
        pair_poll_in(&registry, &sessions, &observations, &request_id)
    })
    .await
}

#[tauri::command]
pub async fn machines_pair_cancel(
    sessions: tauri::State<'_, PairSessionState>,
    request_id: String,
) -> Result<(), String> {
    let sessions = Arc::clone(&sessions.0);
    super::blocking(move || {
        sessions
            .lock()
            .map_err(|error| error.to_string())?
            .remove(&request_id);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn machines_pending_pairs(
    pending: tauri::State<'_, PendingPairState>,
) -> Result<Vec<PendingPairPrompt>, String> {
    let pending = Arc::clone(&pending.0);
    super::blocking(move || {
        pending
            .lock()
            .map(|store| store.snapshot())
            .map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn machines_approve_pair(
    app: tauri::AppHandle,
    pending: tauri::State<'_, PendingPairState>,
    machine_name: String,
    request_id: String,
) -> Result<(), String> {
    let pending = Arc::clone(&pending.0);
    super::blocking(move || {
        let registry = Registry::discover().map_err(|error| error.to_string())?;
        decide_pair_in(&registry, &pending, &machine_name, &request_id, true)?;
        if let Ok(prompts) = pending.lock().map(|store| store.snapshot()) {
            let _ = app.emit("pending-pairs-changed", &prompts);
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn machines_deny_pair(
    app: tauri::AppHandle,
    pending: tauri::State<'_, PendingPairState>,
    machine_name: String,
    request_id: String,
) -> Result<(), String> {
    let pending = Arc::clone(&pending.0);
    super::blocking(move || {
        let registry = Registry::discover().map_err(|error| error.to_string())?;
        decide_pair_in(&registry, &pending, &machine_name, &request_id, false)?;
        if let Ok(prompts) = pending.lock().map(|store| store.snapshot()) {
            let _ = app.emit("pending-pairs-changed", &prompts);
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn machines_clients(name: String) -> Result<Vec<PairedClientView>, String> {
    super::blocking(move || {
        let registry = Registry::discover().map_err(|error| error.to_string())?;
        clients_in(&registry, &name)
    })
    .await
}

#[tauri::command]
pub async fn machines_revoke_client(
    state: tauri::State<'_, MachineState>,
    name: String,
    client_id: String,
) -> Result<(), String> {
    let observations = Arc::clone(&state.0);
    super::blocking(move || {
        let registry = Registry::discover().map_err(|error| error.to_string())?;
        revoke_client_in(&registry, &observations, &name, &client_id)
    })
    .await
}

#[tauri::command]
pub async fn machines_remove(
    state: tauri::State<'_, MachineState>,
    name: String,
) -> Result<(), String> {
    let observations = Arc::clone(&state.0);
    super::blocking(move || {
        let registry = Registry::discover().map_err(|error| error.to_string())?;
        registry.remove(&name).map_err(|error| error.to_string())?;
        machines::ensure_registered(&observations)
    })
    .await
}

pub fn pair_start_in(
    sessions: &Mutex<HashMap<String, ActivePairSession>>,
    input: PairStartInput,
) -> Result<PairStartView, String> {
    let address = input.address.trim().to_string();
    if address.is_empty() {
        return Err("Enter a machine address".into());
    }
    if input.port == 0 {
        return Err("Port must be 1-65535".into());
    }
    let client_name = local_hostname().unwrap_or_else(|| "Barge".to_string());
    let client = DaemonClient::at(base_url(&address, input.port));
    let (started, derived) = client
        .begin_pairing(&client_name)
        .map_err(|error| error.to_string())?;
    let display_name = input
        .existing_name
        .as_deref()
        .or(input.name.as_deref())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&address)
        .trim()
        .to_string();
    let session = ActivePairSession {
        address,
        port: input.port,
        requested_name: input.name.filter(|value| !value.trim().is_empty()),
        machine_id: input.machine_id.filter(|value| !value.trim().is_empty()),
        existing_name: input.existing_name.filter(|value| !value.trim().is_empty()),
        key: *derived.key(),
        created_at: std::time::Instant::now(),
    };
    let mut guard = sessions.lock().map_err(|error| error.to_string())?;
    guard.retain(|_, existing| existing.created_at.elapsed() < PAIR_SESSION_TTL);
    guard.insert(started.request_id.clone(), session);
    drop(guard);
    Ok(PairStartView {
        request_id: started.request_id,
        code: derived.code().to_string(),
        // On this Mac's clock, which is what the dialog counts down against.
        expires_at_unix_ms: {
            let now = now_ms();
            let left = pair_time_left(started.expires_at_unix_ms, now);
            now.saturating_add(u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
        },
        machine_name: display_name,
    })
}

pub fn pair_poll_in(
    registry: &Registry,
    sessions: &Mutex<HashMap<String, ActivePairSession>>,
    observations: &Mutex<Observations>,
    request_id: &str,
) -> Result<PairPollView, String> {
    let session = {
        let mut guard = sessions.lock().map_err(|error| error.to_string())?;
        guard.retain(|_, existing| existing.created_at.elapsed() < PAIR_SESSION_TTL);
        guard
            .get(request_id)
            .cloned()
            .ok_or_else(|| "Pairing session is no longer active".to_string())?
    };
    let display_name = session
        .existing_name
        .as_deref()
        .or(session.requested_name.as_deref())
        .unwrap_or(&session.address)
        .to_string();
    let base = base_url(&session.address, session.port);
    let unauth = DaemonClient::at(&base);
    let status = unauth
        .pair_status(request_id)
        .map_err(|error| error.to_string())?;
    match status.status {
        PairStatus::Pending => Ok(PairPollView {
            status: "pending",
            machine_name: display_name,
        }),
        PairStatus::Denied => {
            remove_session(sessions, request_id);
            Ok(PairPollView {
                status: "denied",
                machine_name: display_name,
            })
        }
        PairStatus::Expired => {
            remove_session(sessions, request_id);
            Ok(PairPollView {
                status: "expired",
                machine_name: display_name,
            })
        }
        PairStatus::Approved => {
            let client_id = status
                .client_id
                .ok_or_else(|| "Daemon approved pairing without a client ID".to_string())?;
            let saved_name = complete_pairing(registry, &session, &base, &client_id)?;
            remove_session(sessions, request_id);
            machines::ensure_registry(registry, observations)?;
            Ok(PairPollView {
                status: "approved",
                machine_name: saved_name,
            })
        }
        PairStatus::Unknown => Err("Daemon returned an unknown pairing status".to_string()),
    }
}

fn remove_session(sessions: &Mutex<HashMap<String, ActivePairSession>>, request_id: &str) {
    if let Ok(mut guard) = sessions.lock() {
        guard.remove(request_id);
    }
}

fn complete_pairing(
    registry: &Registry,
    session: &ActivePairSession,
    base: &str,
    client_id: &str,
) -> Result<String, String> {
    let authed = DaemonClient::at(base).with_client_key(client_id, session.key.to_vec());
    let state = authed.state().map_err(|error| error.to_string())?;
    if !state.is_authenticated() || state.machine_id.trim().is_empty() {
        return Err("Daemon did not return a signed machine identity".into());
    }
    if session
        .machine_id
        .as_ref()
        .is_some_and(|id| id != &state.machine_id)
    {
        return Err("Daemon identity differs from the discovered machine".into());
    }
    let registered = registry.list().map_err(|error| error.to_string())?;
    let target_name = session.existing_name.clone().or_else(|| {
        registered
            .iter()
            .find(|entry| entry.id() == Some(&state.machine_id))
            .map(|entry| entry.name().to_string())
    });
    if let Some(existing_name) = target_name {
        registry
            .pair_verified(
                &existing_name,
                client_id,
                &session.key,
                &state,
                Some((&session.address, session.port)),
            )
            .map_err(|error| error.to_string())?;
        return Ok(existing_name);
    }

    let base_name = session
        .requested_name
        .as_deref()
        .unwrap_or(&session.address);
    let local_name = unique_machine_name(base_name, &registered);
    let machine = Machine::discovered(
        &state.machine_id,
        &local_name,
        &session.address,
        session.port,
    )
    .map_err(|error| error.to_string())?;
    registry.add(machine).map_err(|error| error.to_string())?;
    registry
        .pair_verified(&local_name, client_id, &session.key, &state, None)
        .map_err(|error| error.to_string())?;
    Ok(local_name)
}

fn unique_machine_name(raw: &str, registered: &[Machine]) -> String {
    let base = sanitize_machine_name(raw);
    if !registered.iter().any(|entry| entry.name() == base) {
        return base;
    }
    for n in 2..1000 {
        let suffix = format!("-{n}");
        let max_stem = 64_usize.saturating_sub(suffix.len());
        let stem: String = base.chars().take(max_stem).collect();
        let candidate = format!("{stem}{suffix}");
        if !registered.iter().any(|entry| entry.name() == candidate) {
            return candidate;
        }
    }
    base
}

fn base_url(address: &str, port: u16) -> String {
    let trimmed = address
        .trim()
        .strip_prefix("http://")
        .or_else(|| address.trim().strip_prefix("https://"))
        .unwrap_or(address.trim())
        .trim_end_matches('/');
    let host = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{trimmed}:{port}")
    }
}

pub fn decide_pair_in(
    registry: &Registry,
    pending: &Mutex<PendingPairs>,
    machine_name: &str,
    request_id: &str,
    approve: bool,
) -> Result<(), String> {
    let machine = registry
        .get(machine_name)
        .map_err(|error| error.to_string())?;
    let daemon = lan_client(registry, &machine)?;
    let result = if approve {
        daemon.approve_pair(request_id).map(|_| ())
    } else {
        daemon.deny_pair(request_id).map(|_| ())
    };
    result.map_err(|error| error.to_string())?;
    if let Ok(mut store) = pending.lock() {
        store.remove(request_id);
    }
    Ok(())
}

pub fn clients_in(registry: &Registry, name: &str) -> Result<Vec<PairedClientView>, String> {
    let machine = registry.get(name).map_err(|error| error.to_string())?;
    let creds = registry
        .credentials(machine.name())
        .map_err(|error| error.to_string())?;
    let self_id = creds
        .as_ref()
        .map(|item| item.client_id.as_deref().unwrap_or("legacy").to_string());
    let daemon = lan_client(registry, &machine)?;
    let list = daemon.clients().map_err(|error| error.to_string())?;
    Ok(list
        .clients
        .into_iter()
        .map(|entry| PairedClientView {
            this_client: self_id.as_deref() == Some(entry.id.as_str()),
            id: entry.id,
            name: entry.name,
            paired_at_unix_ms: entry.paired_at_unix_ms,
        })
        .collect())
}

pub fn revoke_client_in(
    registry: &Registry,
    observations: &Mutex<Observations>,
    name: &str,
    client_id: &str,
) -> Result<(), String> {
    let machine = registry.get(name).map_err(|error| error.to_string())?;
    let local_creds = registry
        .credentials(machine.name())
        .map_err(|error| error.to_string())?;
    let daemon = lan_client(registry, &machine)?;
    let revoked = daemon
        .revoke_client(client_id)
        .map_err(|error| error.to_string())?;
    let revoked_self = local_creds.as_ref().is_some_and(|creds| {
        creds.client_id.as_deref() == Some(revoked.client_id.as_str())
            || (creds.client_id.is_none() && revoked.client_id == "legacy")
    });
    if revoked_self {
        if let Err(error) = registry.unpair(machine.name()) {
            eprintln!(
                "Barge could not remove local credentials for {}: {error}",
                machine.name()
            );
        }
        machines::ensure_registry(registry, observations)?;
    }
    Ok(())
}

/// Run one action and record what the daemon accepted. A refusal records
/// nothing, so the state never claims an action the daemon did not take; a
/// wait recorded by [`machines_begin`] is put back.
pub fn action(
    observations: &Mutex<Observations>,
    name: &str,
    operation: &str,
) -> Result<(), String> {
    let result = send(observations, name, operation);
    if result.is_err() {
        if let Ok(mut observations) = observations.lock() {
            observations.refused(name);
        }
    }
    result
}

/// One action, as the window and the menu name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Wake,
    Power(PowerActionKind),
    Cancel,
}

impl Operation {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "wake" => Some(Self::Wake),
            "sleep" => Some(Self::Power(PowerActionKind::Sleep)),
            "restart" => Some(Self::Power(PowerActionKind::Restart)),
            "shutdown" => Some(Self::Power(PowerActionKind::Shutdown)),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }

    /// What the state records before the daemon answers. A cancel predicts
    /// nothing, so it has none.
    fn clicked(self, at_ms: u64) -> Option<LastAction> {
        match self {
            Self::Wake => Some(LastAction::wake(at_ms)),
            Self::Power(kind) => Some(LastAction::power(kind, at_ms, DEFAULT_POWER_DELAY_S)),
            Self::Cancel => None,
        }
    }
}

/// The wait a click records before the daemon answers, so the window and the
/// menu show it at once instead of after the send and a poll.
pub fn clicked(operation: &str, at_ms: u64) -> Option<LastAction> {
    Operation::parse(operation)?.clicked(at_ms)
}

fn send(observations: &Mutex<Observations>, name: &str, operation: &str) -> Result<(), String> {
    let Some(operation) = Operation::parse(operation) else {
        return Err("Unknown machine action".into());
    };
    let registry = Registry::discover().map_err(|error| error.to_string())?;
    let machine = registry.get(name).map_err(|error| error.to_string())?;
    match operation {
        Operation::Wake => {
            barge_machine::wake(&machine, &UdpSender).map_err(|error| error.to_string())?;
            record(observations, &machine, LastAction::wake(now_ms()))
        }
        Operation::Cancel => {
            let reached = routes(&registry, &machine)?
                .run(|daemon| daemon.cancel())
                .map_err(|error| error.to_string())?;
            remember_quietly(&registry, machine.name(), reached.path);
            check_cancelled(&reached.value)?;
            observations
                .lock()
                .map_err(|error| error.to_string())?
                .cancelled(name);
            Ok(())
        }
        Operation::Power(PowerActionKind::Shutdown)
            if observations
                .lock()
                .is_ok_and(|store| store.uses_host_stop(name)) =>
        {
            barge_machine::stop_configured(&machine).map_err(|error| error.to_string())?;
            record(
                observations,
                &machine,
                LastAction::power(PowerActionKind::Shutdown, now_ms(), 0),
            )
        }
        Operation::Power(kind) => power(observations, &registry, &machine, kind),
    }
}

fn power(
    observations: &Mutex<Observations>,
    registry: &Registry,
    machine: &Machine,
    kind: PowerActionKind,
) -> Result<(), String> {
    let reached = routes(registry, machine)?
        .run(|daemon| daemon.power(kind, DEFAULT_POWER_DELAY_S))
        .map_err(|error| error.to_string())?;
    remember_quietly(registry, machine.name(), reached.path);
    // Taken after the daemon accepted the action, so no poll that began before
    // the send can be read as having seen it.
    record(
        observations,
        machine,
        LastAction::power(kind, now_ms(), DEFAULT_POWER_DELAY_S),
    )
}

fn record(
    observations: &Mutex<Observations>,
    machine: &Machine,
    action: LastAction,
) -> Result<(), String> {
    observations
        .lock()
        .map_err(|error| error.to_string())?
        .sent(machine.name(), action);
    Ok(())
}

fn routes(registry: &Registry, machine: &Machine) -> Result<MachineLink, String> {
    machines::link(registry, machine).map_err(|error| error.to_string())
}

fn lan_client(registry: &Registry, machine: &Machine) -> Result<DaemonClient, String> {
    machines::lan_client(registry, machine).map_err(|error| error.to_string())
}

/// Remember the route a command reached the machine by. The action is already
/// done, so a registry that cannot be written is reported and does not fail it.
fn remember_quietly(registry: &Registry, name: &str, path: Path) {
    if let Err(error) = barge_machine::remember_path(registry, name, path) {
        eprintln!("barge: cannot remember the route to {name}: {error}");
    }
}

#[tauri::command]
pub async fn machines_action(
    state: tauri::State<'_, MachineState>,
    name: String,
    operation: String,
) -> Result<(), String> {
    let observations = Arc::clone(&state.0);
    super::blocking(move || action(&observations, &name, &operation)).await
}

#[tauri::command]
pub async fn machines_presence_allow(name: String) -> Result<(), String> {
    super::blocking(move || {
        send_presence(&name, |daemon| {
            daemon.presence_allow(DEFAULT_PRESENCE_ALLOW_TTL_S)
        })
    })
    .await
}

#[tauri::command]
pub async fn machines_presence_auto(name: String) -> Result<(), String> {
    super::blocking(move || send_presence(&name, DaemonClient::presence_auto)).await
}

fn send_presence(
    name: &str,
    send: impl Fn(&DaemonClient) -> barge_machine::Result<PresenceResult>,
) -> Result<(), String> {
    let registry = Registry::discover().map_err(|error| error.to_string())?;
    let machine = registry.get(name).map_err(|error| error.to_string())?;
    let reached = routes(&registry, &machine)?
        .run(send)
        .map_err(|error| error.to_string())?;
    remember_quietly(&registry, machine.name(), reached.path);
    Ok(())
}

/// Record the operator's click at once, so the card and the menu show its wait
/// before the daemon answers. [`machines_action`] puts it back if the send fails.
/// Returns the machines as they now stand, so the window needs no second read.
#[tauri::command]
pub async fn machines_begin(
    state: tauri::State<'_, MachineState>,
    name: String,
    operation: String,
) -> Result<Vec<MachineView>, String> {
    let observations = Arc::clone(&state.0);
    super::blocking(move || {
        let Some(operation) = Operation::parse(&operation) else {
            return Err("Unknown machine action".into());
        };
        let mut views = {
            let mut store = observations.lock().map_err(|error| error.to_string())?;
            if let Some(clicked) = operation.clicked(now_ms()) {
                store.begin(&name, clicked);
            }
            store.snapshot(now_ms())
        };
        machines::enrich_from_account(&mut views);
        Ok(views)
    })
    .await
}

fn check_cancelled(result: &CancelResult) -> Result<(), String> {
    if result.cancelled {
        Ok(())
    } else {
        Err("The daemon did not cancel an action".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge_machine::{
        auth, parse_public_key, KeyPair, PairResponse, PairReveal, PairRole, PairStatusResponse,
        PAIR_COMMIT_RESPONSE_SCHEMA,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const T0: u64 = 1_000_000;

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        let header_end = loop {
            if let Some(position) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break position + 4;
            }

            let read = stream.read(&mut buffer).unwrap();
            assert_ne!(
                read, 0,
                "connection closed before request headers completed"
            );
            request.extend_from_slice(&buffer[..read]);
        };

        let headers = String::from_utf8_lossy(&request[..header_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let body_start = header_end;
        let body_end = body_start + content_length;
        let body_received = request.len().saturating_sub(body_start);
        if body_received < content_length {
            let old_len = request.len();
            request.resize(body_end, 0);
            stream.read_exact(&mut request[old_len..]).unwrap();
        }

        String::from_utf8(request).unwrap()
    }

    #[test]
    fn a_click_records_a_wait_only_where_the_state_can_predict_one() {
        assert_eq!(clicked("wake", T0), Some(LastAction::wake(T0)));
        assert_eq!(
            clicked("shutdown", T0).map(|action| action.fires_at_ms),
            Some(T0 + u64::from(DEFAULT_POWER_DELAY_S) * 1000)
        );
        // A cancel settles at once, and an unknown action is never recorded.
        assert_eq!(clicked("cancel", T0), None);
        assert_eq!(clicked("hibernate", T0), None);
    }

    #[test]
    fn machines_list_returns_registered_machines_without_touching_the_network() {
        use tauri::Manager;

        // A daemon address nothing answers on: any poll would hang until the
        // request timeout and record its failure, so a clean Checking
        // snapshot proves the command never touched the network.
        let temp = barge::testing::TempDir::new("app-machine-list").unwrap();
        let state_dir = temp.child("state");
        Registry::open(&state_dir)
            .unwrap()
            .add(Machine::new("pc", "192.0.2.1", "00:11:22:33:44:55").unwrap())
            .unwrap();

        static ENV_LOCK: Mutex<()> = Mutex::new(());
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(value) => std::env::set_var("BARGE_STATE_DIR", value),
                    None => std::env::remove_var("BARGE_STATE_DIR"),
                }
            }
        }
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = EnvGuard(std::env::var_os("BARGE_STATE_DIR"));
        std::env::set_var("BARGE_STATE_DIR", &state_dir);
        let views = {
            let app = tauri::test::mock_app();
            app.manage(MachineState::default());
            app.manage(MachinePoll::default());
            let state = app.state::<MachineState>();
            tauri::async_runtime::block_on(machines_list(state, app.state()))
        };
        drop(_guard);

        let views = views.unwrap();
        assert_eq!(views.len(), 1);
        let view = &views[0];
        assert_eq!(view.name, "pc");
        assert!(!view.reachable);
        // A poll would have recorded its failure here.
        assert_eq!(view.error, None);
        assert_eq!(view.seen_at_unix_ms, None);
        assert_eq!(view.status.phase, crate::machine_state::Phase::Checking);
        assert!(view.status.offers.is_empty());
    }

    #[test]
    fn cancel_refusal_from_daemon_is_visible() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _request = read_request(&mut stream);
            let body = r#"{"schema":"barge.power-cancel-result/1","cancelled":false}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let result = barge_machine::DaemonClient::at(format!("http://{address}"))
            .cancel()
            .unwrap();
        let error = check_cancelled(&result).unwrap_err();
        assert!(error.contains("did not cancel"));
        server.join().unwrap();
    }

    #[test]
    fn pair_start_and_poll_approved_registers_machine_and_credentials() {
        let temp = barge::testing::TempDir::new("app-pair-approved").unwrap();
        let registry = Registry::open(temp.child("state")).unwrap();
        let sessions = Mutex::new(HashMap::new());
        let observations = Mutex::new(Observations::default());

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let daemon_keys = KeyPair::generate().unwrap();
        let daemon_pub = daemon_keys.public_key_hex();

        let server = std::thread::spawn(move || {
            let mut derived_key = None;
            let mut code = None;
            for step in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let text = read_request(&mut stream);
                let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
                let (status, reply) = match step {
                    0 => {
                        assert!(text.starts_with("POST /v1/pair "));
                        let mut reply = PairResponse::new("req-1", &daemon_pub, 9_999_999);
                        reply.schema = PAIR_COMMIT_RESPONSE_SCHEMA.to_owned();
                        (202, serde_json::to_string(&reply).unwrap())
                    }
                    1 => {
                        assert!(text.starts_with("POST /v1/pair/req-1/reveal "));
                        let req: PairReveal = serde_json::from_str(body).unwrap();
                        let client_pub = parse_public_key(&req.public_key).unwrap();
                        let derived = daemon_keys
                            .derive_v2(&client_pub, PairRole::Daemon)
                            .unwrap();
                        derived_key = Some(*derived.key());
                        code = Some(derived.code().to_owned());
                        (
                            200,
                            serde_json::to_string(&PairStatusResponse::new(
                                "req-1",
                                PairStatus::Pending,
                                None,
                            ))
                            .unwrap(),
                        )
                    }
                    2 | 3 => {
                        assert!(text.starts_with("GET /v1/pair/req-1 "));
                        let (phase, id) = if step == 2 {
                            (PairStatus::Pending, None)
                        } else {
                            (PairStatus::Approved, Some("cid-app".to_owned()))
                        };
                        (
                            200,
                            serde_json::to_string(&PairStatusResponse::new("req-1", phase, id))
                                .unwrap(),
                        )
                    }
                    _ => {
                        assert!(text.contains("x-barge-client-id: cid-app"), "{text}");
                        (
                            200,
                            serde_json::json!({
                                "schema": "barge.machine-state/2", "power": "awake",
                                "observed_at_unix_ms": 42, "machine_id": "mid-linux-pc",
                                "mac": "aa:bb:cc:dd:ee:ff", "broadcast": "192.0.2.255",
                                "sealing_public_key": "11".repeat(32),
                            })
                            .to_string(),
                        )
                    }
                };
                let mac_header = text
                    .lines()
                    .find_map(|line| line.strip_prefix("x-barge-signature: "))
                    .map_or_else(String::new, |signature| {
                        let mac = auth::ResponseMac::new(&derived_key.unwrap(), signature);
                        let tag = mac.sign(status, "json", reply.as_bytes()).unwrap();
                        format!("{}: {tag}\r\n", auth::RESPONSE_SIGNATURE)
                    });
                write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\n{mac_header}Connection: close\r\n\r\n{reply}",
                    reply.len()
                ).unwrap();
            }
            (derived_key.unwrap(), code.unwrap())
        });

        let started = pair_start_in(
            &sessions,
            PairStartInput {
                address: "127.0.0.1".to_string(),
                port,
                name: Some("Linux PC".to_string()),
                machine_id: Some("mid-linux-pc".to_string()),
                existing_name: None,
            },
        )
        .unwrap();
        assert_eq!(started.code.len(), 6);
        // The daemon's expiry is long past by this clock, so the dialog counts
        // the whole lifetime from now.
        let left = started.expires_at_unix_ms - now_ms();
        assert!(
            left > barge_machine::PAIR_TTL_MS - 60_000 && left <= barge_machine::PAIR_TTL_MS,
            "{left}"
        );

        let pending =
            pair_poll_in(&registry, &sessions, &observations, &started.request_id).unwrap();
        assert_eq!(pending.status, "pending");

        let approved =
            pair_poll_in(&registry, &sessions, &observations, &started.request_id).unwrap();
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.machine_name, "linux-pc");

        let (expected_key, expected_code) = server.join().unwrap();
        assert_eq!(started.code, expected_code);

        let saved = registry.get("linux-pc").unwrap();
        assert_eq!(saved.id(), Some("mid-linux-pc"));
        assert_eq!(saved.mac(), Some("aa:bb:cc:dd:ee:ff"));
        assert_eq!(saved.broadcast(), std::net::Ipv4Addr::new(192, 0, 2, 255));
        let creds = registry.credentials("linux-pc").unwrap().unwrap();
        assert_eq!(creds.client_id.as_deref(), Some("cid-app"));
        assert_eq!(creds.key, expected_key);
        assert!(sessions.lock().unwrap().is_empty());
    }

    #[test]
    fn pair_poll_denied_and_expired_clean_up_session() {
        for (pair_status, expected) in [
            (PairStatus::Denied, "denied"),
            (PairStatus::Expired, "expired"),
        ] {
            let temp = barge::testing::TempDir::new("app-pair-outcome").unwrap();
            let registry = Registry::open(temp.child("state")).unwrap();
            let sessions = Mutex::new(HashMap::new());
            let observations = Mutex::new(Observations::default());

            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let daemon_keys = KeyPair::generate().unwrap();
            let daemon_pub = daemon_keys.public_key_hex();

            let server = std::thread::spawn(move || {
                for step in 0..3 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let text = read_request(&mut stream);
                    let (status, reply) = if step == 0 {
                        assert!(text.starts_with("POST /v1/pair "));
                        let mut reply = PairResponse::new("req-1", &daemon_pub, 9_999_999);
                        reply.schema = PAIR_COMMIT_RESPONSE_SCHEMA.to_owned();
                        (202, serde_json::to_string(&reply).unwrap())
                    } else {
                        let status = if step == 1 {
                            PairStatus::Pending
                        } else {
                            pair_status
                        };
                        (
                            200,
                            serde_json::to_string(&PairStatusResponse::new("req-1", status, None))
                                .unwrap(),
                        )
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    )
                    .unwrap();
                }
            });

            let started = pair_start_in(
                &sessions,
                PairStartInput {
                    address: "127.0.0.1".to_string(),
                    port,
                    name: None,
                    machine_id: None,
                    existing_name: None,
                },
            )
            .unwrap();
            let outcome =
                pair_poll_in(&registry, &sessions, &observations, &started.request_id).unwrap();
            assert_eq!(outcome.status, expected);
            assert!(sessions.lock().unwrap().is_empty());
            assert!(registry.list().unwrap().is_empty());
            server.join().unwrap();
        }
    }

    #[test]
    fn clients_revoke_and_pair_decision_commands_work() {
        let temp = barge::testing::TempDir::new("app-clients-decide").unwrap();
        let registry = Registry::open(temp.child("state")).unwrap();
        let observations = Mutex::new(Observations::default());
        let pending = Mutex::new(PendingPairs::default());
        pending.lock().unwrap().sync(vec![PendingPairPrompt {
            machine_name: "linux-pc".to_string(),
            request_id: "req-9".to_string(),
            client_name: "Deck".to_string(),
            code: "123456".to_string(),
            created_at_unix_ms: 10,
            expires_at_unix_ms: 120_010,
        }]);

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        registry
            .add(Machine::discovered("mid-1", "linux-pc", "127.0.0.1", port).unwrap())
            .unwrap();
        registry
            .pair_client("linux-pc", "cid-mac", &[5; 32])
            .unwrap();

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let text = read_request(&mut stream);
                let body = if text.starts_with("POST /v1/pair/req-9/approve ") {
                    r#"{"schema":"barge.pair-approved/1","request_id":"req-9","client":{"id":"cid-deck","name":"Deck","paired_at_unix_ms":200}}"#
                } else if text.starts_with("GET /v1/clients ") {
                    r#"{"schema":"barge.clients/1","clients":[{"id":"cid-mac","name":"Mac","paired_at_unix_ms":100},{"id":"cid-deck","name":"Deck","paired_at_unix_ms":200}]}"#
                } else if text.starts_with("DELETE /v1/clients/cid-mac ") {
                    r#"{"schema":"barge.client-revoked/1","client_id":"cid-mac"}"#
                } else {
                    panic!("unexpected request: {text}");
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });

        decide_pair_in(&registry, &pending, "linux-pc", "req-9", true).unwrap();
        assert!(pending.lock().unwrap().snapshot().is_empty());

        let clients = clients_in(&registry, "linux-pc").unwrap();
        assert_eq!(clients.len(), 2);
        assert!(clients[0].this_client);
        assert!(!clients[1].this_client);

        revoke_client_in(&registry, &observations, "linux-pc", "cid-mac").unwrap();
        assert!(registry.credentials("linux-pc").unwrap().is_none());
        server.join().unwrap();
    }
}
