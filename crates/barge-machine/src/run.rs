//! Initiator-side orchestration for a leased machine.

mod output;
mod source;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use barge::run::{
    missing_outputs, validate_outputs, LogRef, MachineLease, RunOutcome, RunOwner, RunRequest,
    RunResult, RunSourceMode, RunStage,
};
use sha2::{Digest, Sha256};

use crate::{
    auth, base64, wake_configured, DaemonClient, Error, ErrorKind, Machine, MachineLink,
    PowerState, Registry, Result, RunCancelRequest, RunCancelResponse, RunFinishResponse,
    RunHaveRequest, RunHaveResponse, RunLogResponse, RunOutputStream, RunStartRequest,
    RunStartResponse, RunStreamEvent, RunStreamEventKind, RunUploadRequest, RunUploadResponse,
    UdpSender, RUN_CANCEL_RESPONSE_SCHEMA, RUN_FINISH_RESPONSE_SCHEMA, RUN_HAVE_RESPONSE_SCHEMA,
    RUN_LOG_RESPONSE_SCHEMA, RUN_UPLOAD_RESPONSE_SCHEMA,
};

pub use self::output::{fetch_output, FetchedOutput, OutputSelector};
use self::source::Source;

const WAKE_TIMEOUT: Duration = Duration::from_secs(60);
const WAKE_POLL: Duration = Duration::from_secs(1);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const LOG_PATH: &str = "/v1/runs/logs/";

/// Live progress emitted by the remote run client.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunEvent {
    /// The run entered this stage.
    Stage(RunStage),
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
    /// Tree archive source payload acknowledged by the daemon, before base64 encoding.
    UploadedArchive {
        /// Tree archive tar size in bytes.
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
    validate_outputs(&request.outputs, request.outputs_max_bytes)
        .map_err(|error| Error::usage(error.to_string()))?;
    let mut result = initial_result(lease, request);
    if is_cancelled(cancelled) {
        return Ok(early_result(result, RunOutcome::Cancelled));
    }

    let (machine, link) = match Registry::open_read_only(lease.state_dir())
        .and_then(|registry| machine_link(&registry, lease.machine()))
    {
        Ok(target) => target,
        Err(error) => return Ok(before_start(result, RunStage::Connecting, error, cancelled)),
    };
    let connection = match connect(
        machine.name(),
        || {
            link.run(|client| client.state().map(|state| (state.power, client.clone())))
                .map(|reached| reached.value)
        },
        || wake_configured(&machine, &UdpSender).map(|_| ()),
        WAKE_TIMEOUT,
        &mut result.waking_ms,
        events,
        cancelled,
    ) {
        Ok(connection) => connection,
        Err(outcome) => return Ok(early_result(result, outcome)),
    };
    execute(
        &connection.client,
        lease,
        request,
        result,
        connection.wake_window,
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

fn initial_result(lease: &MachineLease, request: &RunRequest) -> RunResult {
    RunResult {
        machine: lease.machine().to_owned(),
        platform: lease.platform().clone(),
        repo: request.source.repo.clone(),
        base: request.source.base.clone(),
        patch_digest: None,
        tree: String::new(),
        toolchain: None,
        command: request.command.clone(),
        started_ms: unix_ms(),
        finished_ms: 0,
        waking_ms: None,
        outcome: RunOutcome::Cancelled,
        log: LogRef {
            digest: String::new(),
            location: String::new(),
        },
        area: None,
        outputs: missing_outputs(&request.outputs),
        source_mode: None,
    }
}

fn execute(
    client: &impl Transport,
    lease: &MachineLease,
    request: &RunRequest,
    mut result: RunResult,
    wake_window: Option<WakeWindow>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> Result<RunResult> {
    if is_cancelled(cancelled) {
        return Ok(early_result(result, RunOutcome::Cancelled));
    }

    events(RunEvent::Stage(RunStage::Syncing));
    let start = match sync(
        client,
        lease,
        request,
        &mut result,
        wake_window,
        events,
        cancelled,
    ) {
        Ok(Some(start)) => start,
        Ok(None) => return Ok(early_result(result, RunOutcome::Cancelled)),
        Err(error) => return Ok(before_start(result, error.stage, error.error, cancelled)),
    };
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

    let timeout = Duration::from_millis(start.budget_ms).saturating_add(Duration::from_secs(120));
    let remote = active.finish(timeout, keepalive, events, cancelled);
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

fn machine_link(registry: &Registry, id: &str) -> Result<(Machine, MachineLink)> {
    let machine = registry.get(id)?;
    let credentials = registry.credentials(machine.name())?;
    let link = MachineLink::for_machine(&machine, credentials);
    Ok((machine, link))
}

#[derive(Debug, Clone, Copy)]
struct WakeWindow {
    started: Instant,
    timeout: Duration,
}

impl WakeWindow {
    fn remaining(self) -> Duration {
        self.timeout.saturating_sub(self.started.elapsed())
    }

    fn elapsed(self) -> Duration {
        self.started.elapsed()
    }
}

#[derive(Debug)]
struct Connection<T> {
    client: T,
    wake_window: Option<WakeWindow>,
}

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
    let wake_window = WakeWindow {
        started: Instant::now(),
        timeout: wake_timeout,
    };
    events(RunEvent::Stage(RunStage::Waking));
    let connected = (|| {
        if !is_cancelled(cancelled) {
            wake()?;
        }
        let mut last_probe_error = None;
        while !is_cancelled(cancelled) {
            match probe() {
                Ok((state, client)) if state != PowerState::Asleep => return Ok(client),
                Err(error)
                    if error.kind() == ErrorKind::Unreachable && !error.response_received() =>
                {
                    last_probe_error = Some(error.message().to_owned());
                }
                Err(error) => return Err(error),
                _ => {}
            }
            let remaining = wake_window.remaining();
            if remaining.is_zero() {
                return Err(Error::new(
                    ErrorKind::Unreachable,
                    match last_probe_error {
                        Some(error) => format!("{machine} did not answer after wake: {error}"),
                        None => format!("{machine} did not answer after wake"),
                    },
                ));
            }
            std::thread::sleep(remaining.min(WAKE_POLL));
        }
        Err(Error::refused("wake cancelled"))
    })();
    *waking_ms = millis(wake_window.elapsed());
    connected
        .map(|client| Connection {
            client,
            wake_window: Some(wake_window),
        })
        .map_err(|error| prestart_outcome(RunStage::Waking, error, cancelled))
}

fn sync(
    client: &impl Transport,
    lease: &MachineLease,
    request: &RunRequest,
    result: &mut RunResult,
    wake_window: Option<WakeWindow>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<Option<RunStartRequest>, SyncError> {
    let budget_ms = millis(request.budget).filter(|ms| *ms > 0).ok_or_else(|| {
        Error::usage("run budget must fit in Unix milliseconds and be at least 1 ms")
    })?;
    let id =
        auth::hex(&auth::random(16).map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?);
    let source = Source::prepare(&request.source, || checkout(lease, &request.owner))?;
    let have_request = RunHaveRequest::new(&request.source.repo, source.commits.clone());
    let have = have_with_wake_retry(
        client,
        &have_request,
        lease.machine(),
        wake_window,
        &mut result.waking_ms,
        events,
        cancelled,
    )?;
    if is_cancelled(cancelled) {
        return Ok(None);
    }
    let upload = source.upload(&have.have, request.source.patch.as_deref())?;
    if is_cancelled(cancelled) {
        return Ok(None);
    }
    let mode = upload.mode;
    result.source_mode = Some(mode);
    if !upload.archive.is_empty() {
        let document =
            RunUploadRequest::new(&id, &request.source.repo, None, encode(&upload.patch))
                .with_archive(encode(&upload.archive));
        let receipt = client.upload(&document).map_err(|error| {
            if error.kind() == ErrorKind::Refused && error.message().contains("unknown field") {
                Error::refused(format!(
                    "remote daemon does not support tree archive uploads (update barged): {error}"
                ))
            } else {
                error
            }
        })?;
        let archive_digest = digest(&upload.archive);
        let patch_digest = (!upload.patch.is_empty()).then(|| digest(&upload.patch));
        if receipt.request_id != id
            || receipt.repo != request.source.repo
            || receipt.bundle_applied
            || receipt.archive_digest.as_deref() != Some(archive_digest.as_str())
            || receipt.patch_digest != patch_digest
        {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "daemon returned a mismatched source upload receipt",
            ));
        }
        result.patch_digest = patch_digest;
        events(RunEvent::UploadedArchive {
            archive_bytes: upload.archive.len(),
            patch_bytes: upload.patch.len(),
        });
    } else if !upload.bundle.is_empty() || !upload.patch.is_empty() {
        let document = RunUploadRequest::new(
            &id,
            &request.source.repo,
            encode(&upload.bundle),
            encode(&upload.patch),
        );
        let receipt = client.upload(&document)?;
        let patch_digest = (!upload.patch.is_empty()).then(|| digest(&upload.patch));
        if receipt.request_id != id
            || receipt.repo != request.source.repo
            || receipt.bundle_applied == upload.bundle.is_empty()
            || receipt.archive_digest.is_some()
            || receipt.patch_digest != patch_digest
        {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "daemon returned a mismatched source upload receipt",
            )
            .into());
        }
        result.patch_digest = patch_digest;
        events(RunEvent::Uploaded {
            bundle_bytes: upload.bundle.len(),
            patch_bytes: upload.patch.len(),
        });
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
            lease.slot(),
            request.owner.clone(),
        );
        start.outputs = request.outputs.clone();
        start.outputs_max_bytes = request.outputs_max_bytes;
        if mode == RunSourceMode::Archive {
            start.source_mode = Some(mode);
        }
        start
    }))
}

fn have_with_wake_retry(
    client: &impl Transport,
    request: &RunHaveRequest,
    machine: &str,
    wake_window: Option<WakeWindow>,
    waking_ms: &mut Option<u64>,
    events: &mut dyn FnMut(RunEvent),
    cancelled: Option<&AtomicBool>,
) -> std::result::Result<RunHaveResponse, SyncError> {
    let mut retried_sync = false;

    loop {
        if let Some(window) = wake_window {
            record_waking_time(window, waking_ms);
        }
        if is_cancelled(cancelled) {
            return Err(SyncError {
                stage: if wake_window.is_some() {
                    RunStage::Waking
                } else {
                    RunStage::Syncing
                },
                error: Error::refused("wake retry cancelled"),
            });
        }
        let have = client.have(request);
        if let Some(window) = wake_window {
            record_waking_time(window, waking_ms);
        }
        match have {
            Ok(response) => return Ok(response),
            Err(error) => {
                let Some(window) = wake_window else {
                    return Err(error.into());
                };
                if error.kind() != ErrorKind::Unreachable || error.response_received() {
                    return Err(error.into());
                }
                let mut last_error = error.message().to_owned();
                if window.remaining().is_zero() {
                    return Err(wake_timeout_error(machine, last_error));
                }
                events(RunEvent::Stage(RunStage::Waking));

                // Probe immediately after the first failed sync request. If a
                // retry also fails, pause before trying again to avoid a tight
                // loop while the network is still returning.
                if retried_sync {
                    sleep_wake_poll(window);
                }
                retried_sync = true;

                loop {
                    if is_cancelled(cancelled) {
                        record_waking_time(window, waking_ms);
                        return Err(SyncError {
                            stage: RunStage::Waking,
                            error: Error::refused("wake retry cancelled"),
                        });
                    }
                    record_waking_time(window, waking_ms);
                    let remaining = window.remaining();
                    if remaining.is_zero() {
                        return Err(wake_timeout_error(machine, last_error));
                    }
                    let probe = client.probe();
                    record_waking_time(window, waking_ms);
                    match probe {
                        Ok(PowerState::Awake | PowerState::Unknown) => {
                            if window.remaining().is_zero() {
                                return Err(wake_timeout_error(machine, last_error));
                            }
                            events(RunEvent::Stage(RunStage::Syncing));
                            break;
                        }
                        Ok(PowerState::Asleep) => {
                            sleep_wake_poll(window);
                        }
                        Err(probe_error)
                            if probe_error.kind() == ErrorKind::Unreachable
                                && !probe_error.response_received() =>
                        {
                            last_error = probe_error.message().to_owned();
                            sleep_wake_poll(window);
                        }
                        Err(error) => {
                            return Err(SyncError {
                                stage: RunStage::Waking,
                                error,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn record_waking_time(window: WakeWindow, waking_ms: &mut Option<u64>) {
    *waking_ms = millis(window.elapsed());
}

fn sleep_wake_poll(window: WakeWindow) {
    let remaining = window.remaining();
    if !remaining.is_zero() {
        std::thread::sleep(remaining.min(WAKE_POLL));
    }
}

fn wake_timeout_error(machine: &str, last_error: String) -> SyncError {
    SyncError {
        stage: RunStage::Waking,
        error: Error::new(
            ErrorKind::Unreachable,
            format!("{machine} did not become ready for syncing after wake: {last_error}"),
        ),
    }
}

fn checkout(lease: &MachineLease, owner: &RunOwner) -> Result<PathBuf> {
    match owner {
        RunOwner::Checkout(path) => Ok(path.clone()),
        RunOwner::Worktree(id) => barge::Barge::open_read_only_with(
            lease.state_dir().to_owned(),
            barge::os::platform(),
            Arc::new(barge::SystemClock::new()),
        )
        .and_then(|barge| barge.worktree_lease_by_id(id))
        .map(|lease| PathBuf::from(lease.path))
        .map_err(|error| Error::new(ErrorKind::Io, error.to_string())),
    }
}

fn encode(bytes: &[u8]) -> Option<String> {
    (!bytes.is_empty()).then(|| base64::encode(bytes))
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
}

impl Transport for DaemonClient {
    fn probe(&self) -> Result<PowerState> {
        self.state().map(|state| state.power)
    }

    fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse> {
        let response: RunHaveResponse = self.run_post("have", request, RUN_HAVE_RESPONSE_SCHEMA)?;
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
            let result = self.read_stream(timeout, keepalive, events);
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
                    RunStreamEventKind::Finished { result } => {
                        finished = Some(*result);
                        return Ok(true);
                    }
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
