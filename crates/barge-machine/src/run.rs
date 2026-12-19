//! Initiator-side orchestration for a leased machine.

mod output;
mod service;
mod source;
mod upload;
mod wake;

pub use service::{start_service, start_service_named};
pub use source::source_from_checkout;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use barge::run::{
    missing_outputs, read_git_relay_policy, validate_cwd, validate_outputs, GitRelayPolicy,
    HostCapacity, LogRef, MachineLease, RemoteLiveState, RemoteLoad, RemoteStateProbe, Resolution,
    RunMode, RunOutcome, RunOwner, RunPreview, RunRequest, RunResult, RunSourceMode, RunStage,
    Waiting,
};
use sha2::{Digest, Sha256};

use crate::{
    auth, base64, git_relay_seal_purpose, parse_public_key, seal_json, wake_configured,
    DaemonClient, EffectiveGitRelay, Error, ErrorKind, GitCredentialFiller, Machine, MachineLink,
    PowerState, Registry, ResolvedSecret, Result, RunCancelRequest, RunCancelResponse,
    RunFinishResponse, RunGitCredentialRequest, RunGitCredentialResponse, RunHaveRequest,
    RunHaveResponse, RunLogResponse, RunOutputStream, RunStartRequest, RunStartResponse,
    RunStreamEvent, RunStreamEventKind, RunUploadRequest, RunUploadResponse, SealContext,
    SecretsConfig, SystemGitCredentialFiller, SystemSecretResolver, UdpSender,
    RUN_CANCEL_RESPONSE_SCHEMA, RUN_FINISH_RESPONSE_SCHEMA, RUN_GIT_CREDENTIAL_RESPONSE_SCHEMA,
    RUN_HAVE_RESPONSE_SCHEMA, RUN_LOG_RESPONSE_SCHEMA, RUN_UPLOAD_RESPONSE_SCHEMA,
    SEAL_PURPOSE_RUN_SECRETS,
};

pub use self::output::{fetch_output, FetchedOutput, OutputSelector};
use self::source::{submodule_urls, Source};
use self::upload::{BinaryUpload, Transfer};
use self::wake::{
    record_waking_time, sleep_wake_poll, wait_until_awake, wake_timeout_error, WakeWait, WakeWindow,
};

const WAKE_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const LOG_PATH: &str = "/v1/runs/logs/";

/// Probes live remote machine state by querying each registered machine's
/// `barged` `GET /v1/state` endpoint.
#[derive(Debug, Clone)]
pub struct DaemonStateProbe {
    state_dir: PathBuf,
}

impl DaemonStateProbe {
    /// Create a probe backed by the machine registry in `state_dir`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
        }
    }
}

impl RemoteStateProbe for DaemonStateProbe {
    fn probe(&self, machine: &str) -> RemoteLiveState {
        let Ok(registry) = Registry::open_read_only(&self.state_dir) else {
            return RemoteLiveState::Unknown;
        };
        let Ok(record) = registry.get(machine) else {
            return RemoteLiveState::Unknown;
        };
        let Ok(credentials) = registry.credentials(record.name()) else {
            return RemoteLiveState::Unknown;
        };
        let link = MachineLink::for_machine(&record, credentials);
        let state = match link.run(DaemonClient::state_with_runs) {
            Ok(reached) => reached.value,
            Err(error) if error.kind() == ErrorKind::Unreachable => return RemoteLiveState::Asleep,
            Err(_) => return RemoteLiveState::Unknown,
        };
        if !crate::backfill(&registry, record.name(), &state)
            .is_ok_and(|saved| saved.id_mismatch.is_none())
        {
            return RemoteLiveState::Unknown;
        }
        match state.power {
            PowerState::Awake => RemoteLiveState::Awake {
                labels: state.mode.map_or_else(Vec::new, |_| state.labels),
                run_capabilities: state.mode.map_or_else(Vec::new, |_| state.run_capabilities),
                run_images: state.run_images,
                native_refusal: native_refusal_from_state(
                    state.run_image.is_some(),
                    state.native_isolation.as_ref(),
                ),
                load: state.load.map(|load| RemoteLoad {
                    mem_available_bytes: load.mem_available_bytes,
                    mem_total_bytes: load.mem_total_bytes,
                    mem_pressure: load.mem_pressure,
                    pressure_level: None,
                    load_per_core: load.load_per_core,
                    user_active: load.user_active,
                    user_active_source: load.user_active_source,
                    presence_source: load.presence_source,
                }),
            },
            PowerState::Asleep => RemoteLiveState::Asleep,
            PowerState::Unknown => RemoteLiveState::Unknown,
        }
    }
}

fn native_refusal_from_state(
    has_default_image: bool,
    isolation: Option<&crate::NativeIsolationState>,
) -> Option<String> {
    if has_default_image {
        return None;
    }
    isolation.filter(|iso| !iso.ready).map(|iso| {
        iso.reason
            .clone()
            .unwrap_or_else(|| "native isolation unavailable".to_string())
    })
}

/// Resolve a platform run with live remote machine state probed from `barged`.
///
/// This is the standard library entry point for consumers (such as Oxide and
/// `barge-cli`) that manage remote `barged` machines: it wires
/// [`DaemonStateProbe`] for the account so memory floors, memory pressure,
/// user-activity skips and live ranking are applied automatically.
pub fn run_resolve(
    barge: &barge::Barge,
    request: &RunRequest,
    wait: Option<Duration>,
    progress: &mut dyn FnMut(Waiting),
) -> barge::Result<Resolution> {
    let probe = DaemonStateProbe::new(barge.state_dir());
    barge.run_resolve_with_probe(request, wait, progress, &probe)
}

/// Like [`run_resolve`], with the caller's host capacity gating host placement.
/// `None` behaves exactly as [`run_resolve`] does.
pub fn run_resolve_with_capacity(
    barge: &barge::Barge,
    request: &RunRequest,
    wait: Option<Duration>,
    progress: &mut dyn FnMut(Waiting),
    capacity: Option<&dyn HostCapacity>,
) -> barge::Result<Resolution> {
    let probe = DaemonStateProbe::new(barge.state_dir());
    barge.run_resolve_with_capacity(request, wait, progress, &probe, capacity)
}

/// Preview a platform run with live remote machine state probed from `barged`.
pub fn run_preview(barge: &barge::Barge, request: &RunRequest) -> barge::Result<RunPreview> {
    let probe = DaemonStateProbe::new(barge.state_dir());
    barge.run_preview_with_probe(request, &probe)
}

/// Live progress emitted by the remote run client.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunEvent {
    /// The run entered this stage.
    Stage(RunStage),
    /// A non-fatal note about initiating or continuing the run.
    Note(String),
    /// A chunk of raw bytes from a remote output pipe.
    Output {
        /// The originating remote pipe.
        stream: RunOutputStream,
        /// Bytes exactly as produced by the command.
        data: Vec<u8>,
    },
    /// Source payload acknowledged by the daemon, before base64 encoding.
    Uploaded {
        /// Git bundle size, or zero when the base was already present.
        bundle_bytes: usize,
        /// Binary patch size, or zero when no patch was sent.
        patch_bytes: usize,
    },
    /// Shallow seed pack acknowledged by the daemon.
    UploadedSeed {
        /// Compressed Git pack size in bytes.
        pack_bytes: usize,
        /// Binary patch size, or zero when no patch was sent.
        patch_bytes: usize,
    },
    /// Tree archive source payload acknowledged by the daemon.
    UploadedArchive {
        /// Tree archive size in bytes as sent, excluding base64 overhead.
        archive_bytes: usize,
        /// Binary patch size, or zero when no patch was sent.
        patch_bytes: usize,
    },
}

/// Run a request on its held machine lease, forwarding progress and raw output.
///
/// A pre-execution failure is recorded as an infrastructure outcome. An
/// unconfirmed outcome after starting is an error. Unwinding after start
/// requests cancellation. Return the machine lease after this call ends.
pub fn run_remote(
    lease: &MachineLease,
    request: &RunRequest,
    events: &mut dyn FnMut(RunEvent),
) -> Result<RunResult> {
    run(lease, request, events, None)
}

/// Like [`run_remote`], with a cancellation flag that another thread or a
/// signal handler can set even while the remote command is silent.
pub fn run_remote_with_cancel(
    lease: &MachineLease,
    request: &RunRequest,
    events: &mut dyn FnMut(RunEvent),
    cancelled: &AtomicBool,
) -> Result<RunResult> {
    run(lease, request, events, Some(cancelled))
}

fn run(
    lease: &MachineLease,
    request: &RunRequest,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> Result<RunResult> {
    // A bad declaration is the caller's error: refuse it before any contact.
    if matches!(request.owner, RunOwner::Worktree(_)) {
        return Err(Error::usage(
            "worktree pools have been removed; pass a checkout path",
        ));
    }
    request
        .version
        .validate_phases(request.prepare.as_deref(), request.command_offline)
        .map_err(|error| Error::usage(error.to_string()))?;
    request
        .version
        .validate_submodules(request.submodules)
        .map_err(|error| Error::usage(error.to_string()))?;
    validate_env_place_defaults(request)?;
    request
        .validate_image()
        .map_err(|error| Error::usage(error.to_string()))?;
    if request.version.is_legacy() && !request.secrets.is_empty() {
        return Err(Error::usage("secrets require run version 2"));
    }
    validate_outputs(&request.outputs, request.outputs_max_bytes)
        .map_err(|error| Error::usage(error.to_string()))?;
    let cwd =
        validate_cwd(request.cwd.as_deref()).map_err(|error| Error::usage(error.to_string()))?;
    let (resolved_secrets, git_relay_config) =
        resolve_remote_credentials(lease.state_dir(), lease.machine(), request)?;

    let mut result = initial_result(lease, request, cwd);
    if is_cancelled(cancelled) {
        return Ok(early_result(result, RunOutcome::Cancelled));
    }

    let (registry, machine, link) =
        match Registry::open_read_only(lease.state_dir()).and_then(|registry| {
            let (machine, link) = machine_link(&registry, lease.machine())?;
            Ok((registry, machine, link))
        }) {
            Ok(target) => target,
            Err(error) => return Ok(before_start(result, RunStage::Connecting, error, cancelled)),
        };
    let connection = match connect(
        machine.name(),
        || {
            link.run(|client| {
                let state = client.state_with_runs()?;
                if !state.is_authenticated() {
                    return Err(Error::refused(
                        "remote runs require a paired daemon with signed responses. Upgrade barged and pair",
                    ));
                }
                let saved = crate::backfill(&registry, machine.name(), &state)?;
                if saved.id_mismatch.is_some() {
                    return Err(Error::refused("daemon machine ID differs from the registered machine"));
                }
                let client = client.clone().with_machine_identity(&saved.machine);
                Ok((state.power, (client, RemoteIdentity::from_state(state)?)))
            })
            .map(|reached| reached.value)
        },
        || wake_configured(&machine, &UdpSender).map(|_| ()),
        wake_timeout(&machine),
        &mut result.waking_ms,
        events,
        cancelled,
    ) {
        Ok(connection) => connection,
        Err(outcome) => return Ok(early_result(result, outcome)),
    };
    let (client, identity) = connection.client;
    let filler = SystemGitCredentialFiller::default();
    let audit = |line: &str| eprintln!("{line}");
    execute_with_secrets(
        &client,
        lease,
        request,
        result,
        connection.wake_window,
        &identity,
        resolved_secrets,
        git_relay_config.as_ref(),
        &filler,
        &audit,
        events,
        cancelled,
    )
    .map(|mut result| {
        if !result.log.location.is_empty() {
            result.log.location = format!("barge://{}{}", lease.machine(), result.log.location);
        }
        result
    })
}

fn resolve_remote_credentials(
    state_dir: &Path,
    machine: &str,
    request: &RunRequest,
) -> Result<(Vec<ResolvedSecret>, Option<GitRelayPolicy>)> {
    let resolved_secrets = if request.secrets.is_empty() {
        Vec::new()
    } else {
        let config = SecretsConfig::read(state_dir)?;
        config.resolve_for_machine(machine, &request.secrets, &SystemSecretResolver::default())?
    };
    let git_relay_config = read_git_relay_policy(state_dir, machine)
        .map_err(|error| Error::new(ErrorKind::UnknownState, error.to_string()))?;

    Ok((resolved_secrets, git_relay_config))
}

fn initial_result(lease: &MachineLease, request: &RunRequest, cwd: Option<String>) -> RunResult {
    RunResult {
        machine: lease.machine().to_owned(),
        platform: lease.platform().clone(),
        repo: request.source.repo.clone(),
        base: request.source.base.clone(),
        patch_digest: None,
        tree: String::new(),
        toolchain: None,
        command: request.command.clone(),
        cwd,
        started_ms: unix_ms(),
        finished_ms: 0,
        waking_ms: None,
        outcome: RunOutcome::Cancelled,
        failed_stage: None,
        log: LogRef {
            digest: String::new(),
            location: String::new(),
        },
        area: None,
        outputs: missing_outputs(&request.outputs),
        source_mode: None,
        image: None,
        mode: None,
        labels: Vec::new(),
    }
}

#[derive(Debug, Clone, Default)]
struct RemoteIdentity {
    machine_id: String,
    mode: Option<RunMode>,
    sealing_public_key: Option<[u8; 32]>,
    supports_cwd: bool,
    submodules_supported: bool,
    env_places_supported: bool,
    images_supported: bool,
    run_images: Vec<String>,
    native_refusal: Option<String>,
}

impl RemoteIdentity {
    fn from_state(state: crate::State) -> Result<Self> {
        let sealing_public_key = state
            .sealing_public_key
            .as_deref()
            .map(parse_public_key)
            .transpose()?;
        let supports_cwd = state.run_capabilities.iter().any(|cap| cap == "cwd");
        let submodules_supported = state.run_capabilities.iter().any(|cap| cap == "submodules");
        let env_places_supported = state.run_capabilities.iter().any(|cap| cap == "env_places");
        let images_supported = state.run_capabilities.iter().any(|cap| cap == "images");
        let native_refusal =
            native_refusal_from_state(state.run_image.is_some(), state.native_isolation.as_ref());
        Ok(Self {
            machine_id: state.machine_id,
            mode: state.mode,
            sealing_public_key,
            supports_cwd,
            submodules_supported,
            env_places_supported,
            images_supported,
            run_images: state.run_images,
            native_refusal,
        })
    }
}

fn validate_env_place_defaults(request: &RunRequest) -> Result<()> {
    if request.version.is_legacy() && !request.env_place_defaults.is_empty() {
        return Err(Error::usage("env_place_defaults require run version 2"));
    }

    const RESERVED_ENV: &[&str] = &["TMPDIR", "TMP", "TEMP", "HOME", "PATH", "USER"];

    for (key, value) in &request.env_place_defaults {
        if key.is_empty() || key.contains('=') || key.contains('\0') {
            return Err(Error::usage(format!(
                "invalid environment key {key:?} in env_place_defaults"
            )));
        }
        if value.contains('\0') {
            return Err(Error::usage(format!(
                "environment variable {key:?} in env_place_defaults contains a NUL byte"
            )));
        }
        if key.starts_with("BARGE_") || RESERVED_ENV.contains(&key.as_str()) {
            return Err(Error::usage(format!(
                "environment variable {key:?} in env_place_defaults is reserved"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
fn execute(
    client: &impl Transport,
    lease: &MachineLease,
    request: &RunRequest,
    result: RunResult,
    wake_window: Option<WakeWindow<'_>>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> Result<RunResult> {
    let identity = RemoteIdentity::default();
    let filler = SystemGitCredentialFiller::default();
    let audit = |_line: &str| {};
    execute_with_secrets(
        client,
        lease,
        request,
        result,
        wake_window,
        &identity,
        Vec::new(),
        None,
        &filler,
        &audit,
        events,
        cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_with_secrets(
    client: &impl Transport,
    lease: &MachineLease,
    request: &RunRequest,
    mut result: RunResult,
    wake_window: Option<WakeWindow<'_>>,
    identity: &RemoteIdentity,
    resolved_secrets: Vec<ResolvedSecret>,
    git_relay_config: Option<&GitRelayPolicy>,
    filler: &dyn GitCredentialFiller,
    audit: &dyn Fn(&str),
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> Result<RunResult> {
    if is_cancelled(cancelled) {
        return Ok(early_result(result, RunOutcome::Cancelled));
    }

    let mut progress = SourceProgress {
        waking_ms: result.waking_ms,
        ..SourceProgress::default()
    };
    let prepared = prepare_start(
        client,
        SyncTarget {
            machine: lease.machine(),
            slot: Some(lease.slot()),
        },
        request,
        &mut progress,
        wake_window,
        identity,
        resolved_secrets,
        git_relay_config,
        events,
        cancelled,
    );
    result.waking_ms = progress.waking_ms;
    result.patch_digest = progress.patch_digest;
    result.source_mode = progress.source_mode;
    let PreparedStart {
        mut start,
        relay_policy,
        secrets,
    } = match prepared {
        Ok(Some(prepared)) => prepared,
        Ok(None) => return Ok(early_result(result, RunOutcome::Cancelled)),
        Err(error) => return Ok(before_start(result, error.stage, error.error, cancelled)),
    };

    let request_digest = start.request_digest();
    if let Err(error) = seal_start(&mut start, &request_digest, identity, secrets) {
        return Ok(before_start(result, RunStage::Syncing, error, cancelled));
    }

    let mut active = ActiveRun::new(client, &start.request_id);
    let keepalive = match client.start(&start) {
        Ok(keepalive) => keepalive,
        Err(error)
            if error.not_sent()
                || matches!(error.kind(), ErrorKind::Refused | ErrorKind::NotFound) =>
        {
            active.armed = false;
            return Ok(before_start(result, RunStage::Syncing, error, cancelled));
        }
        // A lost receipt may still mean acceptance. Attach to the original ID.
        Err(_) => false,
    };

    let relay = relay_policy.as_ref().and_then(|policy| {
        relay_context(
            &start.request_id,
            &request_digest,
            identity,
            policy,
            filler,
            audit,
        )
    });

    let timeout = Duration::from_millis(start.budget_ms).saturating_add(Duration::from_secs(120));
    let remote = active.finish(timeout, keepalive, relay.as_ref(), events, cancelled);
    active.armed = false;
    let mut remote = remote?;
    let path = format!("{LOG_PATH}{}", start.request_id);
    if remote.log.location != path {
        return Err(Error::new(
            ErrorKind::UnknownState,
            "daemon returned an unexpected run log location",
        ));
    }
    remote.waking_ms = result.waking_ms;
    if remote.source_mode.is_none() {
        remote.source_mode = result.source_mode;
    }
    Ok(remote)
}

struct PreparedStart {
    start: RunStartRequest,
    relay_policy: Option<EffectiveGitRelay>,
    secrets: Vec<ResolvedSecret>,
}

#[allow(clippy::too_many_arguments)]
fn prepare_start(
    client: &impl Transport,
    target: SyncTarget<'_>,
    request: &RunRequest,
    progress: &mut SourceProgress,
    wake_window: Option<WakeWindow<'_>>,
    identity: &RemoteIdentity,
    resolved_secrets: Vec<ResolvedSecret>,
    git_relay_config: Option<&GitRelayPolicy>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<Option<PreparedStart>, SyncError> {
    if request.cwd.is_some() && !identity.supports_cwd {
        return Err(Error::refused("remote daemon does not support cwd").into());
    }
    if request.submodules.is_some() && !identity.submodules_supported {
        return Err(Error::refused("remote daemon does not advertise submodule support").into());
    }
    if let Some(image) = &request.image {
        let refusal = if !identity.images_supported {
            Some(format!(
                "remote daemon does not support named run images (required profile {image:?})"
            ))
        } else if !identity.run_images.contains(image) {
            Some(format!(
                "remote daemon does not advertise run image profile {image:?}"
            ))
        } else {
            None
        };
        if let Some(reason) = refusal {
            return Err(Error::refused(reason).into());
        }
    } else if let Some(reason) = &identity.native_refusal {
        return Err(Error::refused(format!("remote daemon refuses native runs: {reason}")).into());
    }
    if !resolved_secrets.is_empty() && identity.sealing_public_key.is_none() {
        return Err(
            Error::refused("remote daemon does not advertise a sealing key for secrets").into(),
        );
    }
    let mut effective_relay =
        EffectiveGitRelay::resolve(git_relay_config, identity.mode, &request.source.repo);
    if request.submodules.is_some() && effective_relay.is_enabled() {
        for url in submodule_urls(&checkout(&request.owner)?, &request.source) {
            effective_relay.declare(&url);
        }
    }
    if matches!(git_relay_config, Some(GitRelayPolicy::Configured { .. }))
        && effective_relay.is_enabled()
        && identity.sealing_public_key.is_none()
    {
        return Err(
            Error::refused("remote daemon does not advertise a sealing key for git_relay").into(),
        );
    }

    events(RunEvent::Stage(RunStage::Syncing));
    let Some(mut start) = sync(
        client,
        target,
        request,
        progress,
        wake_window,
        events,
        cancelled,
    )?
    else {
        return Ok(None);
    };

    if request.version == barge::run::RunVersion::V2 && identity.env_places_supported {
        for (key, value) in &request.env_place_defaults {
            start
                .env
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }

    let relay_active = effective_relay.is_enabled()
        && identity.sealing_public_key.is_some()
        && !request.version.is_legacy();
    if relay_active {
        start.git_relay_phases = effective_relay.phases.clone();
        if identity.submodules_supported {
            start.git_relay_hosts = effective_relay.hosts.clone();
        }
    }
    Ok(Some(PreparedStart {
        start,
        relay_policy: relay_active.then_some(effective_relay),
        secrets: resolved_secrets,
    }))
}

fn seal_start(
    start: &mut RunStartRequest,
    digest: &str,
    identity: &RemoteIdentity,
    secrets: Vec<ResolvedSecret>,
) -> Result<()> {
    if let Some(sealing_key) = identity.sealing_public_key.filter(|_| !secrets.is_empty()) {
        let context = SealContext {
            purpose: SEAL_PURPOSE_RUN_SECRETS,
            run_id: &start.request_id,
            machine_id: &identity.machine_id,
            request_digest: digest,
        };
        start.sealed_secrets = Some(seal_json(&sealing_key, &context, &secrets)?);
    }
    Ok(())
}

fn relay_context<'a>(
    id: &'a str,
    digest: &'a str,
    identity: &'a RemoteIdentity,
    policy: &'a EffectiveGitRelay,
    filler: &'a dyn GitCredentialFiller,
    audit: &'a dyn Fn(&str),
) -> Option<RelayContext<'a>> {
    Some(RelayContext {
        run_id: id,
        machine_id: &identity.machine_id,
        request_digest: digest,
        sealing_public_key: identity.sealing_public_key?,
        policy,
        filler,
        audit,
    })
}

fn machine_link(registry: &Registry, id: &str) -> Result<(Machine, MachineLink)> {
    let machine = registry.get(id)?;
    let credentials = registry.credentials(machine.name())?;
    let link = MachineLink::for_machine(&machine, credentials);
    Ok((machine, link))
}

fn wake_timeout(machine: &Machine) -> Duration {
    machine
        .wake_timeout_s()
        .map_or(WAKE_TIMEOUT, Duration::from_secs)
}

#[derive(Debug)]
struct Connection<T> {
    client: T,
    wake_window: Option<WakeWindow<'static>>,
}

#[derive(Debug)]
struct SyncError {
    stage: RunStage,
    error: Error,
}

impl From<Error> for SyncError {
    fn from(error: Error) -> Self {
        Self {
            stage: RunStage::Syncing,
            error,
        }
    }
}

fn connect<T>(
    machine: &str,
    mut probe: impl FnMut() -> Result<(PowerState, T)>,
    wake: impl FnOnce() -> Result<()>,
    wake_timeout: Duration,
    waking_ms: &mut Option<u64>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<Connection<T>, RunOutcome> {
    match probe() {
        Ok((state, client)) if state != PowerState::Asleep => {
            return Ok(Connection {
                client,
                wake_window: None,
            });
        }
        Err(error) if error.kind() != ErrorKind::Unreachable || error.response_received() => {
            return Err(prestart_outcome(RunStage::Connecting, error, cancelled));
        }
        _ => {}
    }
    if is_cancelled(cancelled) {
        return Err(RunOutcome::Cancelled);
    }
    let wake_window = WakeWindow::start(wake_timeout);
    events(RunEvent::Stage(RunStage::Waking));
    let connected = (|| {
        if is_cancelled(cancelled) {
            return Err(Error::refused("wake cancelled"));
        }
        match wake() {
            Ok(()) => {}
            Err(error) if error.is_wake_command_exit() => {
                if is_cancelled(cancelled) {
                    return Err(Error::refused("wake cancelled"));
                }
                match probe() {
                    Ok((PowerState::Awake, client)) => {
                        events(RunEvent::Note(format!(
                            "{}; machine answered awake",
                            error.message()
                        )));
                        return Ok(client);
                    }
                    _ => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
        wait_until_awake(
            &mut probe,
            WakeWait::after_wake(machine, wake_window, waking_ms, cancelled),
        )
    })();
    *waking_ms = millis(wake_window.elapsed());
    connected
        .map(|client| Connection {
            client,
            wake_window: Some(wake_window),
        })
        .map_err(|error| prestart_outcome(RunStage::Waking, error, cancelled))
}

#[derive(Default)]
struct SourceProgress {
    waking_ms: Option<u64>,
    source_mode: Option<RunSourceMode>,
    patch_digest: Option<String>,
}

struct SyncTarget<'a> {
    machine: &'a str,
    slot: Option<u32>,
}

fn sync(
    client: &impl Transport,
    target: SyncTarget<'_>,
    request: &RunRequest,
    progress: &mut SourceProgress,
    wake_window: Option<WakeWindow<'_>>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<Option<RunStartRequest>, SyncError> {
    let cwd =
        validate_cwd(request.cwd.as_deref()).map_err(|error| Error::usage(error.to_string()))?;
    let budget_ms = if target.slot.is_some() {
        millis(request.budget).filter(|ms| *ms > 0).ok_or_else(|| {
            Error::usage("run budget must fit in Unix milliseconds and be at least 1 ms")
        })?
    } else {
        0
    };
    let id =
        auth::hex(&auth::random(16).map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?);
    if matches!(request.owner, RunOwner::Worktree(_)) {
        return Err(Error::usage("worktree pools have been removed; pass a checkout path").into());
    }
    let source = Source::prepare(&request.source, || checkout(&request.owner))?;
    let have_request = RunHaveRequest::new(&request.source.repo, source.commits.clone());
    let have = sync_request_with_wake_retry(
        client,
        target.machine,
        wake_window,
        &mut progress.waking_ms,
        events,
        cancelled,
        || client.have(&have_request),
    )?;
    if is_cancelled(cancelled) {
        return Ok(None);
    }
    let upload = source.upload(
        &have.have,
        request.source.patch.as_deref(),
        have.max_seed_bytes,
    )?;
    if is_cancelled(cancelled) {
        return Ok(None);
    }
    let transfer = Transfer::prepare(&id, &request.source.repo, upload)?;
    let mode = transfer
        .as_ref()
        .map_or(RunSourceMode::Bundle, |transfer| transfer.mode);
    progress.source_mode = Some(mode);
    if let Some(transfer) = transfer {
        let receipt = sync_request_with_wake_retry(
            client,
            target.machine,
            wake_window,
            &mut progress.waking_ms,
            events,
            cancelled,
            || transfer.send(client),
        )?;
        if receipt != transfer.receipt {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "daemon returned a mismatched source upload receipt",
            )
            .into());
        }
        progress.patch_digest = receipt.patch_digest;
        events(transfer.event);
    }
    Ok((!is_cancelled(cancelled)).then(|| {
        let mut start = RunStartRequest::new(
            id,
            &request.source.repo,
            &request.source.base,
            &request.source.tree,
            request.command.clone(),
            request.env.clone(),
            budget_ms,
            target.slot.unwrap_or_default(),
            request.owner.clone(),
        );
        start.version = request.version;
        start.prepare.clone_from(&request.prepare);
        start.cwd = cwd;
        start.command_offline = request.command_offline;
        start.submodules = request.submodules;
        start.required_labels.clone_from(&request.needs.labels);
        start.image.clone_from(&request.image);
        start.outputs = request.outputs.clone();
        start.outputs_max_bytes = request.outputs_max_bytes;
        if mode != RunSourceMode::Bundle {
            start.source_mode = Some(mode);
        }
        start
    }))
}

fn sync_request_with_wake_retry<T>(
    client: &impl Transport,
    machine: &str,
    wake_window: Option<WakeWindow<'_>>,
    waking_ms: &mut Option<u64>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
    mut request: impl FnMut() -> Result<T>,
) -> std::result::Result<T, SyncError> {
    let Some(window) = wake_window else {
        return request().map_err(Into::into);
    };
    let mut retried = false;

    loop {
        record_waking_time(window, waking_ms);
        if is_cancelled(cancelled) {
            return Err(SyncError {
                stage: RunStage::Waking,
                error: Error::refused("wake retry cancelled"),
            });
        }
        let response = request();
        record_waking_time(window, waking_ms);
        match response {
            Ok(response) => return Ok(response),
            Err(error) => {
                if error.kind() != ErrorKind::Unreachable || error.response_received() {
                    return Err(error.into());
                }
                record_waking_time(window, waking_ms);
                events(RunEvent::Stage(RunStage::Waking));
                if window.remaining().is_zero() {
                    return Err(SyncError {
                        stage: RunStage::Waking,
                        error: wake_timeout_error(
                            machine,
                            "become ready for syncing",
                            Some(error.message()),
                        ),
                    });
                }

                // Don't probe continuously when a failed sync request has
                // already been followed by a successful awake probe.
                if retried {
                    sleep_wake_poll(window);
                }
                retried = true;
                wait_until_awake(
                    || client.probe().map(|state| (state, ())),
                    WakeWait::for_sync_retry(
                        machine,
                        window,
                        waking_ms,
                        cancelled,
                        error.message().to_owned(),
                    ),
                )
                .map_err(|error| SyncError {
                    stage: RunStage::Waking,
                    error,
                })?;
                events(RunEvent::Stage(RunStage::Syncing));
            }
        }
    }
}

fn checkout(owner: &RunOwner) -> Result<PathBuf> {
    match owner {
        RunOwner::Checkout(path) => Ok(path.clone()),
        RunOwner::Worktree(_) => Err(Error::usage(
            "worktree pools have been removed; pass a checkout path",
        )),
    }
}

fn is_cancelled(cancelled: Option<&AtomicBool>) -> bool {
    cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn before_start(
    result: RunResult,
    stage: RunStage,
    error: Error,
    cancelled: Option<&AtomicBool>,
) -> RunResult {
    early_result(result, prestart_outcome(stage, error, cancelled))
}

fn prestart_outcome(stage: RunStage, error: Error, cancelled: Option<&AtomicBool>) -> RunOutcome {
    if is_cancelled(cancelled) {
        RunOutcome::Cancelled
    } else {
        RunOutcome::Infrastructure {
            stage,
            reason: error.to_string(),
        }
    }
}

fn early_result(mut result: RunResult, outcome: RunOutcome) -> RunResult {
    result.finished_ms = unix_ms();
    result.outcome = outcome;
    result
}

fn millis(duration: Duration) -> Option<u64> {
    duration.as_millis().try_into().ok()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(millis)
        .unwrap_or_default()
}

/// Fetch and verify the raw bytes identified by a remote run's [`LogRef`].
/// The machine is resolved in the current Barge account.
pub fn fetch_log(log: &LogRef) -> Result<Vec<u8>> {
    Registry::discover()?.fetch_log(log)
}

impl Registry {
    /// Fetch and verify a remote log using this account's machine registry.
    pub fn fetch_log(&self, log: &LogRef) -> Result<Vec<u8>> {
        fetch_verified_log(log, |name, path| {
            let (_, link) = machine_link(self, name)?;
            link.run(|client| client.run_get(path, RUN_LOG_RESPONSE_SCHEMA))
                .map(|reached| reached.value)
        })
    }
}

/// Splits a remote run's log reference into its machine name and run ID, and
/// checks that its digest is a SHA-256 digest.
fn run_reference(log: &LogRef) -> Result<(&str, &str)> {
    let (name, id) = log
        .location
        .strip_prefix("barge://")
        .and_then(|location| location.split_once(LOG_PATH))
        .ok_or_else(|| Error::usage("expected a remote run log reference"))?;
    if !crate::registry::valid_name(name) {
        return Err(Error::usage(crate::registry::NAME_RULE));
    }
    crate::daemon::validate_path_segment(id, "log ID")?;
    if log
        .digest
        .strip_prefix("sha256:")
        .and_then(|hash| auth::decode(hash, 32))
        .is_none()
    {
        return Err(Error::usage("expected a SHA-256 log digest"));
    }
    Ok((name, id))
}

fn fetch_verified_log(
    log: &LogRef,
    fetch: impl FnOnce(&str, &str) -> Result<RunLogResponse>,
) -> Result<Vec<u8>> {
    let (name, id) = run_reference(log)?;
    let path = format!("{LOG_PATH}{id}");
    let response = fetch(name, &path)?;
    let bytes = decode_bytes(&response.content_base64)?;
    if response.log.location != path
        || response.log.digest != log.digest
        || digest(&bytes) != log.digest
    {
        return Err(Error::new(
            ErrorKind::UnknownState,
            "remote log does not match its reference",
        ));
    }
    Ok(bytes)
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", auth::hex(&Sha256::digest(bytes)))
}

fn decode_bytes(value: &str) -> Result<Vec<u8>> {
    base64::decode(value)
        .ok_or_else(|| Error::new(ErrorKind::UnknownState, "daemon returned invalid base64"))
}

trait Transport: Sync {
    fn probe(&self) -> Result<PowerState>;
    fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse>;
    fn upload(&self, request: &RunUploadRequest) -> Result<RunUploadResponse>;
    fn upload_source(&self, _request: &BinaryUpload) -> Result<RunUploadResponse> {
        Err(Error::refused("binary source uploads are unavailable"))
    }
    fn start(&self, request: &RunStartRequest) -> Result<bool>;
    fn stream(
        &self,
        path: &str,
        timeout: Duration,
        idle_timeout: Option<Duration>,
        events: &mut dyn FnMut(RunStreamEvent) -> Result<bool>,
    ) -> Result<()>;
    fn result(&self, path: &str) -> Result<RunFinishResponse>;
    fn cancel(&self, id: &str);
    fn git_credential(
        &self,
        _id: &str,
        _request: &RunGitCredentialRequest,
    ) -> Result<RunGitCredentialResponse> {
        Err(Error::refused("git credential relay is unavailable"))
    }
}

impl Transport for DaemonClient {
    fn probe(&self) -> Result<PowerState> {
        self.state().map(|state| state.power)
    }

    fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse> {
        let response: RunHaveResponse =
            self.run_post("have?source=1", request, RUN_HAVE_RESPONSE_SCHEMA)?;
        if response.repo != request.repo {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "daemon returned a mismatched commit probe",
            ));
        }
        Ok(response)
    }

    fn upload(&self, request: &RunUploadRequest) -> Result<RunUploadResponse> {
        self.run_post("upload", request, RUN_UPLOAD_RESPONSE_SCHEMA)
    }

    fn upload_source(&self, request: &BinaryUpload) -> Result<RunUploadResponse> {
        self.run_upload_source(request.length, &request.sha256, &mut request.body()?)
    }

    fn start(&self, request: &RunStartRequest) -> Result<bool> {
        let (response, keepalive) = self.run_start(request)?;
        if response != RunStartResponse::new(&request.request_id) {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "daemon returned a mismatched run start receipt",
            ));
        }
        Ok(keepalive)
    }

    fn stream(
        &self,
        path: &str,
        timeout: Duration,
        idle_timeout: Option<Duration>,
        events: &mut dyn FnMut(RunStreamEvent) -> Result<bool>,
    ) -> Result<()> {
        self.run_stream(path, timeout, idle_timeout, events)
    }

    fn result(&self, path: &str) -> Result<RunFinishResponse> {
        self.run_get_with_timeout(path, RUN_FINISH_RESPONSE_SCHEMA, RECOVERY_TIMEOUT)
    }

    fn cancel(&self, id: &str) {
        let _: Result<RunCancelResponse> = self.run_post(
            &format!("{id}/cancel"),
            &RunCancelRequest::default(),
            RUN_CANCEL_RESPONSE_SCHEMA,
        );
    }

    fn git_credential(
        &self,
        id: &str,
        request: &RunGitCredentialRequest,
    ) -> Result<RunGitCredentialResponse> {
        self.run_post(
            &format!("{id}/git-credential"),
            request,
            RUN_GIT_CREDENTIAL_RESPONSE_SCHEMA,
        )
    }
}

struct RelayContext<'a> {
    run_id: &'a str,
    machine_id: &'a str,
    request_digest: &'a str,
    sealing_public_key: [u8; 32],
    policy: &'a EffectiveGitRelay,
    filler: &'a dyn GitCredentialFiller,
    audit: &'a dyn Fn(&str),
}

impl RelayContext<'_> {
    fn handle(
        &self,
        credential_id: String,
        phase: barge::run::RunPhase,
        protocol: &str,
        host: &str,
        path: Option<&str>,
    ) -> RunGitCredentialRequest {
        let safe_host = sanitize_audit(host);
        let safe_path = path.map(sanitize_audit).unwrap_or_default();
        if let Err(reason) = self.policy.check(phase, protocol, host, path) {
            (self.audit)(&format!(
                "barge: git credential relay run={} phase={} host={} path={} decision=refused reason={reason:?}",
                self.run_id,
                phase.as_str(),
                safe_host,
                safe_path,
            ));
            return RunGitCredentialRequest::refuse(credential_id, reason);
        }
        match self.filler.fill(protocol, host, path) {
            Ok(Some(cred)) => {
                let purpose = git_relay_seal_purpose(&credential_id);
                let context = SealContext {
                    purpose: &purpose,
                    run_id: self.run_id,
                    machine_id: self.machine_id,
                    request_digest: self.request_digest,
                };
                match seal_json(&self.sealing_public_key, &context, &cred) {
                    Ok(sealed) => {
                        (self.audit)(&format!(
                            "barge: git credential relay run={} phase={} host={} path={} decision=allowed",
                            self.run_id,
                            phase.as_str(),
                            safe_host,
                            safe_path,
                        ));
                        RunGitCredentialRequest::allow(credential_id, sealed)
                    }
                    Err(_) => {
                        (self.audit)(&format!(
                            "barge: git credential relay run={} phase={} host={} path={} decision=refused reason=\"sealing failed\"",
                            self.run_id,
                            phase.as_str(),
                            safe_host,
                            safe_path,
                        ));
                        RunGitCredentialRequest::refuse(credential_id, "cannot seal credential")
                    }
                }
            }
            Ok(None) | Err(_) => {
                (self.audit)(&format!(
                    "barge: git credential relay run={} phase={} host={} path={} decision=refused reason=\"no credential available\"",
                    self.run_id,
                    phase.as_str(),
                    safe_host,
                    safe_path,
                ));
                RunGitCredentialRequest::refuse(credential_id, "no credential available")
            }
        }
    }
}

fn sanitize_audit(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

struct ActiveRun<'a, T: Transport> {
    transport: &'a T,
    endpoints: RunStartResponse,
    armed: bool,
}

impl<'a, T: Transport> ActiveRun<'a, T> {
    fn new(transport: &'a T, id: &str) -> Self {
        Self {
            transport,
            endpoints: RunStartResponse::new(id),
            armed: true,
        }
    }

    fn finish(
        &self,
        timeout: Duration,
        keepalive: bool,
        relay: Option<&RelayContext<'_>>,
        events: &mut dyn FnMut(RunEvent),
        cancelled: Option<&AtomicBool>,
    ) -> Result<RunResult> {
        let cancel_sent = AtomicBool::new(false);
        let (stream, finished) = std::thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            if let Some(cancelled) = cancelled {
                let cancel_sent = &cancel_sent;
                scope.spawn(move || loop {
                    if cancelled.load(Ordering::Relaxed) {
                        cancel_sent.store(true, Ordering::Relaxed);
                        self.transport.cancel(&self.endpoints.request_id);
                        return;
                    }
                    if wait.recv_timeout(Duration::from_millis(100))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                });
            }
            let result = self.read_stream(timeout, keepalive, relay, events);
            drop(done);
            result
        });
        if let Some(result) = finished {
            return Ok(result);
        }
        if is_cancelled(cancelled) && !cancel_sent.load(Ordering::Relaxed) {
            self.transport.cancel(&self.endpoints.request_id);
            cancel_sent.store(true, Ordering::Relaxed);
        }
        match self.transport.result(&self.endpoints.result_path) {
            Ok(response) if response.request_id == self.endpoints.request_id => Ok(response.result),
            answer => {
                if is_cancelled(cancelled) && !cancel_sent.load(Ordering::Relaxed) {
                    self.transport.cancel(&self.endpoints.request_id);
                }
                let stream_reason = stream.err().map_or_else(
                    || "connection lost: missing Finished event".to_string(),
                    |error| {
                        if error.kind() == ErrorKind::Unreachable {
                            format!("connection lost: {error}")
                        } else {
                            error.to_string()
                        }
                    },
                );
                let result_reason = answer.err().map_or_else(
                    || "mismatched run ID".to_string(),
                    |error| error.to_string(),
                );
                Err(Error::new(
                    ErrorKind::Unreachable,
                    format!("outcome of remote run {} is unconfirmed (stream: {stream_reason}; result: {result_reason})", self.endpoints.request_id),
                ))
            }
        }
    }

    fn read_stream(
        &self,
        timeout: Duration,
        keepalive: bool,
        relay: Option<&RelayContext<'_>>,
        events: &mut dyn FnMut(RunEvent),
    ) -> (Result<()>, Option<RunResult>) {
        let mut finished = None;
        let stream = self.transport.stream(
            &self.endpoints.stream_path,
            timeout,
            keepalive.then_some(STREAM_IDLE_TIMEOUT),
            &mut |event| {
                match event.event {
                    RunStreamEventKind::Stage {
                        stage: RunStage::Syncing,
                    } => {}
                    RunStreamEventKind::Stage { stage } => events(RunEvent::Stage(stage)),
                    RunStreamEventKind::Output {
                        stream,
                        data_base64,
                    } => {
                        events(RunEvent::Output {
                            stream,
                            data: decode_bytes(&data_base64)?,
                        });
                    }
                    RunStreamEventKind::GitCredentialRequest {
                        credential_id,
                        phase,
                        protocol,
                        host,
                        path,
                    } => {
                        let answer = match relay {
                            Some(handler) => handler.handle(
                                credential_id,
                                phase,
                                &protocol,
                                &host,
                                path.as_deref(),
                            ),
                            None => RunGitCredentialRequest::refuse(
                                credential_id,
                                "git credential relay is disabled",
                            ),
                        };
                        let _ = self
                            .transport
                            .git_credential(&self.endpoints.request_id, &answer);
                    }
                    RunStreamEventKind::Finished { result } => {
                        finished = Some(*result);
                        return Ok(true);
                    }
                    RunStreamEventKind::Unknown => {}
                }
                Ok(false)
            },
        );
        (stream, finished)
    }
}

impl<T: Transport> Drop for ActiveRun<'_, T> {
    fn drop(&mut self) {
        if self.armed {
            self.transport.cancel(&self.endpoints.request_id);
        }
    }
}

#[cfg(test)]
mod tests;
