//! Remote run executor: source mirror/patch sync, Barge build areas, slot
//! exclusivity, live event streaming, cancellation and bounded log retention.

mod archive;
mod awake;
mod environment;
pub mod exec;
mod git;
pub mod git_credentials;
mod logs;
mod outputs;
mod places;
pub(crate) mod private;
pub(crate) mod registry;
mod service;
pub(crate) use service::{ServiceInspector, ServiceTunnel};
mod isolation;
mod landlock;
mod native_unit;
mod start;
mod submodules;
pub(crate) mod transient;
mod upload;

pub(crate) use logs::{LogChunk, RetainedLog, RetainedOutput};
use submodules::{MaterializeConfig, MaterializedSubmodules, SubmoduleFailure};

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{
    missing_outputs, validate_outputs, AreaUse, LogRef, OutputRecord, Platform, RunMode,
    RunOutcome, RunPhase, RunResult, RunSourceMode, RunStage, SubmoduleMode,
};
use barge::{Absent, Area, AreaSpec, Barge, ErrorKind as BargeErrorKind, Hold, Mode};
use barge_machine::{
    auth, base64, default_relay_hosts, git_relay_seal_purpose, unseal_json, KeyPair,
    RelayedGitCredential, ResolvedSecret, RunCancelResponse, RunFinishResponse,
    RunGitCredentialRequest, RunGitCredentialResponse, RunHaveRequest, RunHaveResponse, RunImage,
    RunOutputStream, RunStartRequest, RunStreamEventKind, RunUploadRequest, RunUploadResponse,
    SealContext, SecretPresentation,
};
use sha2::{Digest, Sha256};

use crate::config::RunsConfig;
use crate::config::DEFAULT_KEEP_AWAKE_AFTER_S;
use crate::runs::archive::ArchiveBody;
use crate::runs::awake::{ActiveRun, RunAwake};
use crate::runs::environment::LoginEnvironment;
use crate::runs::exec::{
    ContainerPhase, ContainerRun, ContainerStorage, HostEnv, ToolchainFailure,
};
use crate::runs::git_credentials::{AuditLogger, PhaseSecrets, RelayHook, SecretRedactor};
use crate::runs::logs::{LogStore, LogWriter};
use crate::runs::places::{expand_place_vars, RunPlaces, PLACE_VARS};
use crate::runs::registry::{RunHandle, RunRegistry, SlotGuard, StagedUpload, StreamAttach};
use crate::{Clock, PowerController};

const ARCHIVE_LOG_NOTICE: &str = "barge: source sent as a tree archive (shallow checkout); the work tree has no .git, so build scripts that call git will fail\n";

const AREA_NAMESPACE: &str = "barged";
const MIRRORS_AREA: &str = "mirrors";
const BUILDS_AREA: &str = "builds";
const LOGS_AREA: &str = "logs";
const LOGS_ROOT_ID: &str = "run-logs";
const CARGO_HOME_AREA: &str = "cargo-home";
const CARGO_HOME_ROOT_ID: &str = "shared";

/// Domain errors returned by [`RunManager`]; HTTP status mapping lives in `server.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    Disabled,
    BadRequest(String),
    TooLarge(String),
    NotFound(String),
    Conflict { code: &'static str, message: String },
    Internal(String),
}

struct StageFailure {
    stage: RunStage,
    reason: String,
    tree: String,
    toolchain: Option<String>,
    area: Option<AreaUse>,
}

/// What a run is waiting for between budget checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunWait {
    Child,
    Output,
    Mirror,
}

/// A budget measured from the start of a run or subprocess on the same clock.
#[derive(Clone, Copy)]
struct RunBudget<'a> {
    clock: &'a dyn Clock,
    started: Instant,
    limit: Duration,
}

impl<'a> RunBudget<'a> {
    fn start(clock: &'a dyn Clock, limit: Duration) -> Self {
        Self {
            clock,
            started: clock.now_monotonic(),
            limit,
        }
    }

    fn with_limit(self, limit: Duration) -> Self {
        Self { limit, ..self }
    }

    fn remaining(self) -> Duration {
        if self.limit == Duration::MAX {
            return Duration::MAX;
        }
        self.limit.saturating_sub(
            self.clock
                .now_monotonic()
                .saturating_duration_since(self.started),
        )
    }
}

struct PipelineOutput {
    outcome: RunOutcome,
    failed_stage: Option<RunStage>,
    tree: String,
    toolchain: Option<String>,
    area: Option<AreaUse>,
    outputs: Vec<OutputRecord>,
}

struct PreparedRun<'a> {
    image: Option<&'a str>,
    barge: Barge,
    volume: String,
    builds_area: Area,
    build_root_id: String,
    build_root_path: PathBuf,
    build_hold: Hold,
    places: Option<RunPlaces>,
    shared_cargo_home: Option<PathBuf>,
    _cargo_home_hold: Option<Hold>,
    checkout_dir: PathBuf,
    work_dir: PathBuf,
    mirror_dir: Option<PathBuf>,
    verified_tree: String,
    run_env: BTreeMap<String, String>,
}

struct SyncInput<'a> {
    image: Option<&'a str>,
    volume: &'a str,
    request: &'a RunStartRequest,
    repo_hash: &'a str,
    staged_upload: &'a StagedUpload,
    source_mode: RunSourceMode,
    handle: &'a Arc<RunHandle>,
}

impl StageFailure {
    fn sync(reason: impl Into<String>) -> Self {
        Self {
            stage: RunStage::Syncing,
            reason: reason.into(),
            tree: String::new(),
            toolchain: None,
            area: None,
        }
    }

    fn sync_from_run_error(error: RunError) -> Self {
        Self::sync(run_error_message(error))
    }

    fn toolchain(reason: impl Into<String>, tree: String, area: Option<AreaUse>) -> Self {
        Self {
            stage: RunStage::Toolchain,
            reason: reason.into(),
            tree,
            toolchain: None,
            area,
        }
    }
}

/// Manages remote runs, Barge storage areas, mirror locking, slot exclusivity
/// and retained logs.
pub struct RunManager {
    enabled: bool,
    mode: Option<RunMode>,
    labels: Vec<String>,
    volume: Option<String>,
    barge_state_dir: Option<PathBuf>,
    barge_override: Option<Barge>,
    machine_name: String,
    log_retention_s: u64,
    max_services: u32,
    max_service_ttl_s: u64,
    max_service_tunnels: u16,
    outputs_max_bytes: u64,
    max_seed_bytes: u64,
    max_submodule_bytes: u64,
    env: BTreeMap<String, String>,
    mounts: Vec<barge_machine::RunMount>,
    git_https_rewrite: bool,
    relay_git_https_rewrite: bool,
    git_https_rewrite_hosts: Vec<String>,
    image: Option<String>,
    images: BTreeMap<String, String>,
    keep_awake_after_s: u64,
    /// Daemon state directory, where the podman-use marker lives.
    state_dir: Option<PathBuf>,
    /// What no run container may mount.
    private: private::PrivatePaths,
    machine_id: String,
    sealing_key: Option<Arc<KeyPair>>,
    audit_log: AuditLogger,
    resolved_image: Mutex<Option<RunImage>>,
    exec_helper: PathBuf,
    clock: Arc<dyn Clock>,
    host_env: HostEnv,
    login_env: LoginEnvironment,
    registry: Arc<RunRegistry>,
    power: Option<PowerController>,
    awake: Option<RunAwake>,
    native_isolation: isolation::NativeIsolation,
}

impl fmt::Debug for RunManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunManager")
            .field("enabled", &self.enabled)
            .field("volume", &self.volume)
            .field("machine_name", &self.machine_name)
            .field("log_retention_s", &self.log_retention_s)
            .field("git_https_rewrite", &self.git_https_rewrite)
            .field("relay_git_https_rewrite", &self.relay_git_https_rewrite)
            .field("git_https_rewrite_hosts", &self.git_https_rewrite_hosts)
            .field("image", &self.image)
            .field("has_sealing_key", &self.sealing_key.is_some())
            .finish_non_exhaustive()
    }
}

impl RunManager {
    pub fn new(config: &RunsConfig, machine_name: String, clock: Arc<dyn Clock>) -> Self {
        Self {
            enabled: config.enabled,
            mode: config.mode,
            labels: Vec::new(),
            volume: config.volume.clone(),
            barge_state_dir: config.barge_state_dir.clone(),
            barge_override: None,
            machine_name,
            log_retention_s: config.log_retention_s,
            max_services: config.max_services,
            max_service_ttl_s: config.max_service_ttl_s,
            max_service_tunnels: config.max_service_tunnels,
            outputs_max_bytes: config.outputs_max_bytes,
            max_seed_bytes: config.max_seed_bytes,
            max_submodule_bytes: config.max_submodule_bytes,
            env: config.env.clone(),
            mounts: config.mounts.clone(),
            git_https_rewrite: config.effective_git_https_rewrite(),
            relay_git_https_rewrite: config.allows_relay_git_https_rewrite(),
            git_https_rewrite_hosts: config.effective_git_https_rewrite_hosts(),
            image: config.image.clone(),
            images: config.images.clone(),
            keep_awake_after_s: DEFAULT_KEEP_AWAKE_AFTER_S,
            state_dir: None,
            private: private::PrivatePaths::default(),
            machine_id: String::new(),
            sealing_key: None,
            audit_log: git_credentials::default_audit_logger(),
            resolved_image: Mutex::new(None),
            exec_helper: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("barged")),
            clock,
            host_env: HostEnv::from_process(),
            login_env: LoginEnvironment::default(),
            registry: Arc::new(RunRegistry::new(
                config.log_retention_s,
                config.max_services,
            )),
            power: None,
            awake: None,
            native_isolation: isolation::native_isolation(config.isolation),
        }
    }

    /// Validate runtime prerequisites at daemon startup. First removes what an
    /// earlier daemon left running, whatever this configuration says, and fails
    /// startup if that cannot be verified. When runs are enabled, verifies all
    /// configured images exist in local Podman storage and records the default
    /// image ID for `/v1/state`.
    pub fn validate_startup(&self) -> crate::Result<()> {
        exec::validate_operator_env(&self.env)?;
        let marker = self
            .state_dir
            .as_ref()
            .map(|dir| dir.join(transient::PODMAN_USED_MARKER));
        let podman_used_before = marker.as_ref().is_some_and(|path| path.is_file());
        transient::reconcile_leftovers(&self.host_env, podman_used_before).map_err(|reason| {
            crate::Error::new(format!(
                "cannot clear runs left by an earlier barged: {reason}"
            ))
        })?;
        let native_used_before = self
            .state_dir
            .as_ref()
            .is_some_and(|dir| dir.join(transient::NATIVE_UNIT_MARKER).is_file());
        transient::reconcile_native_units(&self.host_env, native_used_before).map_err(
            |reason| {
                crate::Error::new(format!(
                    "cannot clear native runs left by an earlier barged: {reason}"
                ))
            },
        )?;
        if !self.enabled {
            return Ok(());
        }
        if let Err(reason) = self.native_ready() {
            eprintln!("barged: warning: native runs are refused: {reason}");
        }
        let mode = self.mode.ok_or_else(|| {
            crate::Error::new(
                "runs.enabled requires runs.mode; set it to \"managed\" or \"workstation\"",
            )
        })?;
        self.login_env.snapshot(mode, &self.host_env)?;
        if self.image.is_some() || !self.images.is_empty() {
            // Recorded before any container can start, so a later start that cannot
            // verify cleanup refuses to proceed, whatever the image setting then is.
            let marker = marker.ok_or_else(|| {
                crate::Error::new("run images need a daemon state directory to record Podman use")
            })?;
            transient::record_use(&marker).map_err(crate::Error::new)?;
        }
        if let Some(image) = self.image.as_deref() {
            let info = exec::validate_image(&self.host_env, "runs.image", image)?;
            *lock(&self.resolved_image) = Some(info);
        }
        for (name, image) in &self.images {
            exec::validate_image(&self.host_env, &format!("runs.images[{name:?}]"), image)?;
        }
        Ok(())
    }

    /// The configured remote-run podman image and its inspected ID, when
    /// `runs.enabled` and `runs.image` are set.
    pub fn run_image(&self) -> Option<RunImage> {
        if !self.enabled {
            return None;
        }
        if let Some(info) = lock(&self.resolved_image).clone() {
            return Some(info);
        }
        self.image.as_ref().map(|reference| RunImage {
            reference: reference.clone(),
            id: None,
        })
    }

    pub(crate) fn mode(&self) -> Option<RunMode> {
        self.mode.filter(|_| self.enabled)
    }

    pub(crate) fn image_profiles(&self) -> impl Iterator<Item = &String> {
        self.images.keys()
    }

    pub(crate) fn labels(&self) -> &[String] {
        &self.labels
    }

    pub(crate) fn with_labels(mut self, labels: Vec<String>) -> Self {
        self.labels = labels;
        self
    }

    pub(crate) fn with_service_environment(mut self) -> crate::Result<Self> {
        if self.enabled {
            let (host, shell) = environment::service_environment()?;
            self.host_env = host;
            self.login_env = LoginEnvironment::for_shell(shell);
        }
        Ok(self)
    }

    /// Cancel all active runs and wait up to `timeout` for them to stop (and
    /// clean up any running podman containers) before daemon exit.
    pub fn shutdown(&self, timeout: Duration) {
        if let Some(awake) = &self.awake {
            awake.shutdown();
        }
        let cancelled = self.registry.cancel_all();
        if cancelled == 0 && self.registry.active_count() == 0 {
            return;
        }
        let deadline = Instant::now() + timeout;
        while self.registry.active_count() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Use `power` to keep the machine awake while each run is active.
    pub fn with_power(mut self, power: PowerController) -> Self {
        self.awake = Some(RunAwake::new(
            self.keep_awake_after_s,
            Arc::clone(&self.clock),
            power.clone(),
        ));
        self.power = Some(power);
        self
    }

    /// Set how long a Linux machine stays awake after its last run.
    pub(crate) fn with_keep_awake_after_s(mut self, seconds: u64) -> Self {
        self.keep_awake_after_s = seconds;
        if let Some(power) = &self.power {
            let hook = self.awake.as_ref().and_then(RunAwake::release_hook);
            let awake = RunAwake::new(seconds, Arc::clone(&self.clock), power.clone());
            if let Some(hook) = hook {
                awake.on_release(hook);
            }
            self.awake = Some(awake);
        }
        self
    }

    /// Tell `hook` whenever the last keep-awake lock is released. The daemon
    /// uses it to hand idle suspend back to the desktop.
    pub(crate) fn on_lock_release(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        if let Some(awake) = &self.awake {
            awake.on_release(hook);
        }
    }

    /// Whether this build holds keep-awake locks at all.
    pub(crate) fn keeps_awake(&self) -> bool {
        self.awake.is_some()
    }

    /// Unfinished runs and service runs, counted apart so the idle hand-back
    /// can tell ordinary work from a service lease.
    pub(crate) fn awake_work(&self) -> (usize, usize) {
        self.registry.awake_counts()
    }

    pub(crate) fn keep_awake_until_unix_ms(&self) -> Option<u64> {
        self.awake
            .as_ref()
            .and_then(RunAwake::keep_awake_until_unix_ms)
    }

    pub(crate) fn release_linger_for_power_action(&self) {
        if let Some(awake) = &self.awake {
            awake.release_linger();
        }
    }

    /// Runs accepted and not yet finished. A power action is refused while
    /// this is nonzero.
    pub fn active_runs(&self) -> usize {
        self.registry.active_count()
    }

    /// Inject a [`Barge`] instance (e.g. with `FakeOs` and `TempDir`) for tests.
    pub fn with_barge(mut self, barge: Barge) -> Self {
        self.barge_override = Some(barge);
        self
    }

    /// Inject `HOME`, `PATH` and `USER` for deterministic tests.
    pub fn with_host_env(mut self, host_env: HostEnv) -> Self {
        self.host_env = host_env;
        self
    }

    /// Override the `barged` executable bind-mounted into containers for
    /// `__exec-wait` (tests pass `CARGO_BIN_EXE_barged`).
    pub fn with_exec_helper(mut self, path: PathBuf) -> Self {
        self.exec_helper = path;
        self
    }

    /// Set the daemon state directory, where the podman-use marker is kept.
    /// Refuse a run container whose mounts would expose one of these.
    pub(crate) fn with_private_paths(mut self, private: private::PrivatePaths) -> Self {
        self.private = private;
        self
    }

    #[cfg(test)]
    pub(crate) fn private_paths(&self) -> &private::PrivatePaths {
        &self.private
    }

    pub fn with_state_dir(mut self, dir: PathBuf) -> Self {
        self.state_dir = Some(dir);
        self
    }

    /// Set the daemon's stable machine ID and static X25519 sealing keypair.
    pub fn with_sealing_key(mut self, machine_id: String, key: Arc<KeyPair>) -> Self {
        self.machine_id = machine_id;
        self.sealing_key = Some(key);
        self
    }

    /// Override the journal audit log sink (for tests).
    pub fn with_audit_log(mut self, logger: AuditLogger) -> Self {
        self.audit_log = logger;
        self
    }

    pub fn mounts(&self) -> &[barge_machine::RunMount] {
        &self.mounts
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn now_unix_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    fn require_enabled(&self) -> std::result::Result<&str, RunError> {
        if !self.enabled {
            return Err(RunError::Disabled);
        }
        self.volume.as_deref().ok_or_else(|| {
            RunError::Internal("runs.enabled is true but runs.volume is not configured".to_string())
        })
    }

    fn open_barge(&self) -> std::result::Result<Barge, RunError> {
        if let Some(barge) = &self.barge_override {
            return Ok(barge.clone());
        }
        match &self.barge_state_dir {
            Some(dir) => Barge::open_with(
                dir.clone(),
                barge::os::platform(),
                Arc::new(barge::SystemClock::new()),
            )
            .map_err(|error| RunError::Internal(format!("cannot open Barge state: {error}"))),
            None => Barge::open()
                .map_err(|error| RunError::Internal(format!("cannot open Barge state: {error}"))),
        }
    }

    /// Handle `POST /v1/runs/have`.
    pub fn have(&self, request: &RunHaveRequest) -> std::result::Result<RunHaveResponse, RunError> {
        let volume = self.require_enabled()?;
        validate_repo(&request.repo)?;
        for commit in &request.commits {
            git::validate_commit_sha(commit).map_err(|e| RunError::BadRequest(e.to_string()))?;
        }
        let barge = self.open_barge()?;
        let area = declare_area(&barge, volume, MIRRORS_AREA)?;
        let repo_hash = git::repo_hash(&request.repo);
        let root_id = format!("mirror-{repo_hash}");
        let mirror_mutex = self.registry.mirror_lock(&repo_hash);
        let _guard = lock(&mirror_mutex);

        let have = match area.resolve(&root_id) {
            Ok(root) => git::commits_present(&self.host_env, &root.path, &request.commits)
                .map_err(|e| RunError::Internal(e.to_string()))?,
            Err(error) if error.kind() == BargeErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(RunError::Internal(format!(
                    "cannot inspect mirror: {error}"
                )))
            }
        };
        let mut response = RunHaveResponse::new(request.repo.clone(), have);
        response.max_seed_bytes = Some(self.max_seed_bytes);
        Ok(response)
    }

    /// Handle `POST /v1/runs/upload`.
    pub fn upload(
        &self,
        request: &RunUploadRequest,
    ) -> std::result::Result<RunUploadResponse, RunError> {
        let volume = self.require_enabled()?;
        validate_request_id(&request.request_id)?;
        validate_repo(&request.repo)?;

        if request.bundle_base64.is_some() && request.archive_base64.is_some() {
            return Err(RunError::BadRequest(
                "cannot supply both bundle_base64 and archive_base64".into(),
            ));
        }

        let bundle_bytes =
            match &request.bundle_base64 {
                Some(encoded) => Some(base64::decode(encoded).ok_or_else(|| {
                    RunError::BadRequest("bundle_base64 is not valid base64".into())
                })?),
                None => None,
            };
        let archive_bytes = match &request.archive_base64 {
            Some(encoded) => Some(base64::decode(encoded).ok_or_else(|| {
                RunError::BadRequest("archive_base64 is not valid base64".into())
            })?),
            None => None,
        };
        let patch_bytes =
            match &request.patch_base64 {
                Some(encoded) => Some(base64::decode(encoded).ok_or_else(|| {
                    RunError::BadRequest("patch_base64 is not valid base64".into())
                })?),
                None => None,
            };

        let repo_hash = git::repo_hash(&request.repo);
        let bundle_applied = bundle_bytes.is_some();
        if let Some(bytes) = bundle_bytes {
            self.ingest_mirror(&self.open_barge()?, volume, &repo_hash, |path| {
                git::apply_bundle(&self.host_env, path, &request.request_id, &bytes)
            })?;
        }

        let archive = archive_bytes
            .map(|bytes| {
                let digest = payload_digest(&bytes);
                let archive = ArchiveBody::Memory(bytes);
                archive
                    .validate()
                    .map_err(|e| RunError::BadRequest(format!("invalid tree archive: {e}")))?;
                Ok((digest, archive))
            })
            .transpose()?;
        let patch = patch_bytes.map(|bytes| (payload_digest(&bytes), bytes));
        let patch_digest = patch.as_ref().map(|(digest, _)| digest.clone());
        let archive_digest = archive.as_ref().map(|(digest, _)| digest.clone());
        self.registry.stage_upload(
            &request.request_id,
            &repo_hash,
            patch,
            archive,
            self.now_unix_ms(),
        );
        Ok(RunUploadResponse::new(
            &request.request_id,
            &request.repo,
            bundle_applied,
            patch_digest,
        )
        .with_archive_digest(archive_digest))
    }

    fn ingest_mirror(
        &self,
        barge: &Barge,
        volume: &str,
        repo_hash: &str,
        ingest: impl FnOnce(&Path) -> crate::Result<()>,
    ) -> std::result::Result<(), RunError> {
        let area = declare_area(barge, volume, MIRRORS_AREA)?;
        let root_id = format!("mirror-{repo_hash}");
        let mirror_mutex = self.registry.mirror_lock(repo_hash);
        let _guard = lock(&mirror_mutex);
        let root = ensure_adopted_root(&area, &root_id, "mirror")?;
        let _hold = area
            .hold(&root.id, Mode::Exclusive)
            .map_err(|e| RunError::Internal(format!("cannot hold mirror root: {e}")))?;
        ingest(&root.path)
            .map_err(|e| RunError::BadRequest(format!("cannot ingest Git source: {e}")))
    }

    /// Handle `POST /v1/runs/<id>/git-credential`.
    pub fn answer_git_credential(
        &self,
        request_id: &str,
        answer: &RunGitCredentialRequest,
    ) -> std::result::Result<RunGitCredentialResponse, RunError> {
        let _ = self.require_enabled()?;
        validate_request_id(request_id)?;
        validate_request_id(&answer.credential_id)?;
        let handle = self
            .registry
            .get(request_id, self.clock.now_unix_ms())
            .ok_or_else(|| RunError::NotFound(format!("unknown run {request_id:?}")))?;
        let delivered = match &answer.sealed {
            Some(sealed) => {
                let key = self.sealing_key.as_deref().ok_or_else(|| {
                    RunError::Internal("daemon sealing key is not configured".to_string())
                })?;
                let purpose = git_relay_seal_purpose(&answer.credential_id);
                let context = SealContext {
                    purpose: &purpose,
                    run_id: request_id,
                    machine_id: &self.machine_id,
                    request_digest: handle.request_digest(),
                };
                let cred: RelayedGitCredential =
                    unseal_json(key, &context, sealed).map_err(|_| {
                        RunError::BadRequest(
                            "cannot unseal git credential relay payload".to_string(),
                        )
                    })?;
                if !self.registry.claim_sealed_payload(sealed.digest()) {
                    return Err(RunError::Conflict {
                        code: "replayed_secret",
                        message: "sealed git credential payload has already been used".to_string(),
                    });
                }
                handle.deliver_git_credential(&answer.credential_id, Ok(cred))
            }
            None => {
                let reason = answer
                    .refused_reason
                    .clone()
                    .unwrap_or_else(|| "refused by initiator".to_string());
                handle.deliver_git_credential(&answer.credential_id, Err(reason))
            }
        };
        Ok(RunGitCredentialResponse::new(
            request_id,
            &answer.credential_id,
            delivered,
        ))
    }

    /// Attach to `GET /v1/runs/<id>/stream`.
    pub(crate) fn attach_stream(
        &self,
        request_id: &str,
    ) -> std::result::Result<StreamAttach, RunError> {
        let _ = self.require_enabled()?;
        validate_request_id(request_id)?;
        let handle = self
            .registry
            .get(request_id, self.clock.now_unix_ms())
            .ok_or_else(|| RunError::NotFound(format!("unknown run {request_id:?}")))?;
        Ok(handle.attach_stream())
    }

    /// Handle `POST /v1/runs/<id>/cancel`.
    pub fn cancel(&self, request_id: &str) -> std::result::Result<RunCancelResponse, RunError> {
        let _ = self.require_enabled()?;
        validate_request_id(request_id)?;
        let handle = self
            .registry
            .get(request_id, self.clock.now_unix_ms())
            .ok_or_else(|| RunError::NotFound(format!("unknown run {request_id:?}")))?;
        let cancelled = handle.cancel();
        Ok(RunCancelResponse::new(request_id, cancelled))
    }

    /// Handle `GET /v1/runs/<id>/result`.
    pub fn result(&self, request_id: &str) -> std::result::Result<RunFinishResponse, RunError> {
        let _ = self.require_enabled()?;
        validate_request_id(request_id)?;
        let handle = self
            .registry
            .get(request_id, self.clock.now_unix_ms())
            .ok_or_else(|| RunError::NotFound(format!("unknown run {request_id:?}")))?;
        match handle.result() {
            Some(result) => Ok(RunFinishResponse::new(request_id, result)),
            None => Err(RunError::Conflict {
                code: "run_in_progress",
                message: format!("run {request_id:?} has not finished yet"),
            }),
        }
    }

    /// Refuse declared outputs that are malformed or exceed the daemon's cap,
    /// before the run is registered.
    fn validate_outputs(&self, request: &RunStartRequest) -> std::result::Result<(), RunError> {
        validate_outputs(&request.outputs, request.outputs_max_bytes)
            .map_err(|e| RunError::BadRequest(e.to_string()))?;
        match request.outputs_max_bytes {
            Some(total) if !request.outputs.is_empty() && total > self.outputs_max_bytes => {
                Err(RunError::BadRequest(format!(
                    "outputs_max_bytes {total} exceeds this daemon's runs.outputs_max_bytes limit of {}",
                    self.outputs_max_bytes
                )))
            }
            _ => Ok(()),
        }
    }

    fn log_store(&self, dir: PathBuf) -> LogStore {
        LogStore::new(dir, self.log_retention_s, Arc::downgrade(&self.registry))
    }

    /// The store holding retained logs and outputs for this account's volume.
    fn retained_logs(&self, request_id: &str) -> std::result::Result<LogStore, RunError> {
        let volume = self.require_enabled()?;
        let barge = self.open_barge()?;
        let logs_area = declare_area(&barge, volume, LOGS_AREA)?;
        match logs_area.resolve(LOGS_ROOT_ID) {
            Ok(root) => Ok(self.log_store(root.path)),
            Err(error) if error.kind() == BargeErrorKind::NotFound => Err(RunError::NotFound(
                format!("no log retained for run {request_id:?}"),
            )),
            Err(error) => Err(RunError::Internal(format!(
                "cannot open logs area: {error}"
            ))),
        }
    }

    /// Handle `GET /v1/runs/logs/<id>`.
    pub(crate) fn open_log(&self, request_id: &str) -> std::result::Result<RetainedLog, RunError> {
        validate_request_id(request_id)?;
        let store = self.retained_logs(request_id)?;
        let now = self.clock.now_unix_ms();
        store
            .open(request_id, now)
            .map_err(|e| RunError::Internal(e.to_string()))?
            .ok_or_else(|| RunError::NotFound(format!("no log retained for run {request_id:?}")))
    }

    /// Handle `GET /v1/runs/outputs/<id>/<index>`: the collected output, opened
    /// for streaming.
    pub(crate) fn fetch_output(
        &self,
        request_id: &str,
        index: usize,
    ) -> std::result::Result<RetainedOutput, RunError> {
        validate_request_id(request_id)?;
        let store = self.retained_logs(request_id)?;
        let now = self.clock.now_unix_ms();
        store
            .fetch_output(request_id, index, now)
            .map_err(|e| RunError::Internal(e.to_string()))?
            .ok_or_else(|| {
                RunError::NotFound(format!(
                    "no output {index} collected for run {request_id:?}"
                ))
            })
    }

    /// Hold the machine awake for one run. If the lock is refused, the run is
    /// logged once and goes ahead without it.
    fn keep_awake(&self, request_id: &str) -> Option<ActiveRun> {
        self.awake.as_ref().map(|awake| awake.begin_run(request_id))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_run(
        &self,
        volume: &str,
        request: RunStartRequest,
        image: Option<String>,
        secrets: Vec<ResolvedSecret>,
        repo_hash: String,
        staged_upload: StagedUpload,
        handle: Arc<RunHandle>,
        slot_guard: Option<SlotGuard>,
    ) {
        // Held from the first stage, so a long sync counts too. It lives on this
        // stack frame, so a panic or an early return releases it.
        let keep_awake = self.keep_awake(&request.request_id);
        let started_ms = self.clock.now_unix_ms();
        let patch_digest = staged_upload.patch.as_ref().map(|p| p.digest.clone());
        let source_mode = request.source_mode.unwrap_or_else(|| {
            if staged_upload.archive.is_some() {
                RunSourceMode::Archive
            } else {
                RunSourceMode::Bundle
            }
        });
        let platform = Platform {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        };

        let pipeline = catch_unwind(AssertUnwindSafe(|| {
            let prepared = self.prepare_sync_stage(SyncInput {
                image: image.as_deref(),
                volume,
                request: &request,
                repo_hash: &repo_hash,
                staged_upload: &staged_upload,
                source_mode,
                handle: &handle,
            })?;
            self.execute_prepared_run(&request, secrets, prepared, &handle)
        }));

        let output = match pipeline {
            Ok(Ok(out)) => out,
            Ok(Err(_)) if handle.service_sync_cancelled() => PipelineOutput {
                outcome: RunOutcome::Cancelled,
                failed_stage: None,
                tree: String::new(),
                toolchain: None,
                area: None,
                outputs: missing_outputs(&request.outputs),
            },
            Ok(Err(failure)) => PipelineOutput {
                outcome: RunOutcome::Infrastructure {
                    stage: failure.stage,
                    reason: failure.reason,
                },
                failed_stage: None,
                tree: failure.tree,
                toolchain: failure.toolchain,
                area: failure.area,
                outputs: missing_outputs(&request.outputs),
            },
            Err(_) => PipelineOutput {
                outcome: RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: "internal executor panic".to_string(),
                },
                failed_stage: None,
                tree: String::new(),
                toolchain: None,
                area: None,
                outputs: missing_outputs(&request.outputs),
            },
        };

        let finished_ms = self.clock.now_unix_ms();
        let outputs = output.outputs;
        let log = match lock(handle.log()).take() {
            Some(writer) => writer.finish(finished_ms, outputs.clone()),
            None => LogRef {
                digest: format!("sha256:{}", auth::hex(&Sha256::digest([]))),
                location: LogStore::location_for(&request.request_id),
            },
        };

        // Release the slot before publishing the terminal result so a caller
        // reacting to `Finished` never hits a spurious `409 slot_busy`.
        drop(slot_guard);

        let result = RunResult {
            machine: self.machine_name.clone(),
            platform,
            repo: request.repo,
            base: request.base,
            patch_digest,
            tree: output.tree,
            toolchain: output.toolchain,
            command: request.command,
            cwd: request.cwd,
            started_ms,
            finished_ms,
            waking_ms: None,
            outcome: output.outcome,
            failed_stage: output.failed_stage,
            log,
            area: output.area,
            outputs,
            source_mode: Some(source_mode),
            image,
            mode: self.mode(),
            labels: self.labels.clone(),
        };
        handle.finish(finished_ms, result);
        // After `Finished`, so a zero-linger hand-back that the release wakes
        // never sees this run as still active and declines for good. The linger
        // (if any) starts here, so a caller reacting to `Finished` still finds
        // the machine kept awake deliberately.
        drop(keep_awake);
    }

    fn prepare_sync_stage<'a>(
        &self,
        sync: SyncInput<'a>,
    ) -> std::result::Result<PreparedRun<'a>, StageFailure> {
        let SyncInput {
            image,
            volume,
            request,
            repo_hash,
            staged_upload,
            source_mode,
            handle,
        } = sync;
        let barge = self
            .open_barge()
            .map_err(StageFailure::sync_from_run_error)?;
        barge
            .admit(volume)
            .map_err(|e| StageFailure::sync(format!("volume {volume:?} cannot admit run: {e}")))?;

        let writer = declare_area(&barge, volume, LOGS_AREA)
            .and_then(|area| {
                let root = ensure_adopted_root(&area, LOGS_ROOT_ID, "logs")?;
                let hold = area
                    .try_hold(&root.id, Mode::Shared)
                    .map_err(|e| RunError::Internal(format!("cannot hold logs area: {e}")))?
                    .ok_or_else(|| {
                        RunError::Internal("logs area is exclusively held".to_owned())
                    })?;
                self.log_store(root.path)
                    .create_writer(
                        &request.request_id,
                        self.clock.now_unix_ms(),
                        handle.service().is_some(),
                        hold,
                    )
                    .map_err(|e| RunError::Internal(e.to_string()))
            })
            .map_err(StageFailure::sync_from_run_error)?;
        *lock(handle.log()) = Some(writer);

        handle.push_event(
            self.clock.now_unix_ms(),
            RunStreamEventKind::Stage {
                stage: RunStage::Syncing,
            },
        );
        if source_mode == RunSourceMode::Archive {
            handle.output(
                self.now_unix_ms(),
                RunOutputStream::Stderr,
                ARCHIVE_LOG_NOTICE.as_bytes(),
            );
        }

        let (builds_area, build_root) = handle
            .build_workspace(&barge, volume, repo_hash, request.slot)
            .map_err(StageFailure::sync_from_run_error)?;

        let build_hold = builds_area
            .try_hold(&build_root.id, Mode::Exclusive)
            .map_err(|e| {
                StageFailure::sync(format!(
                    "cannot hold build area root {}: {e}",
                    build_root.id
                ))
            })?
            .ok_or_else(|| {
                StageFailure::sync(format!(
                    "build area root {} is currently held",
                    build_root.id
                ))
            })?;

        let checkout_dir = build_root.path.join("checkout");
        let staged_patch = staged_upload.patch.as_ref().map(|p| p.data.as_slice());
        if staged_upload.archive.is_some() && source_mode != RunSourceMode::Archive {
            return Err(StageFailure {
                stage: RunStage::Syncing,
                reason: "run staged a tree archive but requested a mirror checkout".to_string(),
                tree: String::new(),
                toolchain: None,
                area: area_use(&builds_area, &build_root.id),
            });
        }
        let allow_submodules = request.submodules == Some(SubmoduleMode::Checkout);
        let (verified_tree, mirror_dir) = match source_mode {
            RunSourceMode::Archive => {
                let archive = staged_upload.archive.as_ref().ok_or_else(|| StageFailure {
                    stage: RunStage::Syncing,
                    reason: format!(
                        "tree archive for run {:?} was not uploaded",
                        request.request_id
                    ),
                    tree: String::new(),
                    toolchain: None,
                    area: area_use(&builds_area, &build_root.id),
                })?;
                let tree = git::sync_archive_checkout(
                    &self.host_env,
                    &checkout_dir,
                    &request.base,
                    &archive.data,
                    staged_patch,
                    &request.expected_tree,
                )
                .map_err(|e| StageFailure {
                    stage: RunStage::Syncing,
                    reason: e.to_string(),
                    tree: String::new(),
                    toolchain: None,
                    area: area_use(&builds_area, &build_root.id),
                })?;
                (tree, None)
            }
            RunSourceMode::Bundle | RunSourceMode::Seed => {
                let mirrors_area = declare_area(&barge, volume, MIRRORS_AREA)
                    .map_err(StageFailure::sync_from_run_error)?;
                let mirror_root_id = format!("mirror-{repo_hash}");
                let mirror_root = mirrors_area.resolve(&mirror_root_id).map_err(|e| {
                    StageFailure::sync(format!(
                        "mirror for repo {:?} is unavailable: {e}",
                        request.repo
                    ))
                })?;
                let mirror_mutex = self.registry.mirror_lock(repo_hash);
                let _mirror_guard = lock(&mirror_mutex);
                let tree = git::sync_checkout(
                    &self.host_env,
                    &mirror_root.path,
                    &checkout_dir,
                    &request.base,
                    staged_patch,
                    &request.expected_tree,
                    allow_submodules,
                )
                .map_err(|e| StageFailure {
                    stage: RunStage::Syncing,
                    reason: e.to_string(),
                    tree: String::new(),
                    toolchain: None,
                    area: area_use(&builds_area, &build_root.id),
                })?;
                (tree, Some(mirror_root.path))
            }
            RunSourceMode::Unknown => {
                return Err(StageFailure::sync("run request has an unknown source mode"));
            }
        };

        let work_dir = if allow_submodules {
            checkout_dir.clone()
        } else {
            barge::run::resolve_cwd(&checkout_dir, request.cwd.as_deref()).map_err(|error| {
                StageFailure {
                    stage: RunStage::Syncing,
                    reason: error.to_string(),
                    tree: verified_tree.clone(),
                    toolchain: None,
                    area: area_use(&builds_area, &build_root.id),
                }
            })?
        };

        let places = if request.version.is_legacy() {
            None
        } else {
            Some(RunPlaces::create(&barge, volume, &build_root.path)?)
        };
        let caller_env = if let Some(places) = places.as_ref() {
            let place_paths = places
                .directories(&checkout_dir)
                .map(|path| path.to_string_lossy().into_owned());
            let place_vars: [(&str, &str); 4] =
                std::array::from_fn(|index| (PLACE_VARS[index], place_paths[index].as_str()));
            request
                .env
                .iter()
                .map(|(key, value)| (key.clone(), expand_place_vars(value, &place_vars)))
                .collect()
        } else {
            request.env.clone()
        };
        let run_env = self
            .mode()
            .ok_or_else(|| crate::Error::new("runs.mode is missing"))
            .and_then(|mode| self.login_env.snapshot(mode, &self.host_env))
            .and_then(|mut env| {
                env.extend(caller_env);
                exec::build_run_env(
                    &self.host_env,
                    env,
                    &self.env,
                    &build_root.path,
                    places.as_ref(),
                    self.git_https_rewrite,
                    &self.git_https_rewrite_hosts,
                )
            })
            .map_err(|e| StageFailure {
                stage: RunStage::Syncing,
                reason: e.to_string(),
                tree: verified_tree.clone(),
                toolchain: None,
                area: area_use(&builds_area, &build_root.id),
            })?;

        let (shared_cargo_home, cargo_home_hold) = if request.version.is_legacy() && image.is_some()
        {
            let cargo_area = declare_area(&barge, volume, CARGO_HOME_AREA)
                .map_err(StageFailure::sync_from_run_error)?;
            let cargo_root = ensure_adopted_root(&cargo_area, CARGO_HOME_ROOT_ID, "cargo-home")
                .map_err(StageFailure::sync_from_run_error)?;
            let hold = cargo_area
                .try_hold(&cargo_root.id, Mode::Shared)
                .map_err(|e| {
                    StageFailure::sync(format!(
                        "cannot hold shared cargo home {}: {e}",
                        cargo_root.id
                    ))
                })?
                .ok_or_else(|| {
                    StageFailure::sync(format!(
                        "shared cargo home {} is exclusively held",
                        cargo_root.id
                    ))
                })?;
            (Some(cargo_root.path), Some(hold))
        } else {
            (None, None)
        };

        Ok(PreparedRun {
            image,
            barge,
            volume: volume.to_owned(),
            builds_area,
            build_root_id: build_root.id,
            build_root_path: build_root.path,
            build_hold,
            places,
            shared_cargo_home,
            _cargo_home_hold: cargo_home_hold,
            checkout_dir,
            work_dir,
            mirror_dir,
            verified_tree,
            run_env,
        })
    }

    fn execute_prepared_run(
        &self,
        request: &RunStartRequest,
        secrets: Vec<ResolvedSecret>,
        mut prepared: PreparedRun<'_>,
        handle: &Arc<RunHandle>,
    ) -> std::result::Result<PipelineOutput, StageFailure> {
        if let Some(places) = prepared.places.take() {
            return Ok(self.execute_generic_run(request, secrets, prepared, places, handle));
        }
        let PreparedRun {
            image,
            barge,
            volume,
            builds_area,
            build_root_id,
            build_root_path,
            build_hold,
            places: _,
            shared_cargo_home,
            _cargo_home_hold,
            checkout_dir,
            work_dir,
            mirror_dir,
            verified_tree,
            run_env,
        } = prepared;

        if image.is_some() {
            exec::ensure_cargo_cache_dirs(&self.host_env.home);
        }
        let toolchain_container =
            image
                .zip(shared_cargo_home.as_deref())
                .map(|(image, cargo_home)| ContainerRun {
                    image,
                    name: exec::container_name(&request.request_id, ContainerPhase::Toolchain),
                    host_env: &self.host_env,
                    build_root: &build_root_path,
                    storage: ContainerStorage::Legacy(cargo_home),
                    offline: false,
                    mirror_dir: mirror_dir.as_deref(),
                    extra_mirror_dirs: &[],
                    exec_helper: &self.exec_helper,
                    cred_socket: None,
                    secrets_dir: None,
                    private: &self.private,
                });
        let command_container =
            image
                .zip(shared_cargo_home.as_deref())
                .map(|(image, cargo_home)| ContainerRun {
                    image,
                    name: exec::container_name(&request.request_id, ContainerPhase::Command),
                    host_env: &self.host_env,
                    build_root: &build_root_path,
                    storage: ContainerStorage::Legacy(cargo_home),
                    offline: false,
                    mirror_dir: mirror_dir.as_deref(),
                    extra_mirror_dirs: &[],
                    exec_helper: &self.exec_helper,
                    cred_socket: None,
                    secrets_dir: None,
                    private: &self.private,
                });

        if handle.cancel_flag().load(Ordering::SeqCst) {
            drop(build_hold);
            return Ok(PipelineOutput {
                outcome: RunOutcome::Cancelled,
                failed_stage: None,
                tree: verified_tree,
                toolchain: None,
                area: area_use(&builds_area, &build_root_id),
                outputs: missing_outputs(&request.outputs),
            });
        }

        handle.push_event(
            self.clock.now_unix_ms(),
            RunStreamEventKind::Stage {
                stage: RunStage::Toolchain,
            },
        );
        let total_budget = Duration::from_millis(request.budget_ms);
        let budget = RunBudget::start(self.clock.as_ref(), total_budget);
        let toolchain_native = if toolchain_container.is_none() {
            self.native_run_unit(
                exec::container_name(&request.request_id, ContainerPhase::Toolchain),
                &build_root_path,
                &barge,
                &volume,
                None,
            )
        } else {
            Ok(None)
        };
        let toolchain = match toolchain_native
            .map_err(ToolchainFailure::Infrastructure)
            .and_then(|native| {
                exec::check_toolchain(
                    &checkout_dir,
                    &work_dir,
                    &request.command,
                    &run_env,
                    budget,
                    handle.cancel_flag(),
                    toolchain_container.as_ref(),
                    native.as_ref(),
                )
            }) {
            Ok(toolchain) => toolchain,
            Err(ToolchainFailure::Cancelled) => {
                drop(build_hold);
                return Ok(PipelineOutput {
                    outcome: RunOutcome::Cancelled,
                    failed_stage: None,
                    tree: verified_tree,
                    toolchain: None,
                    area: area_use(&builds_area, &build_root_id),
                    outputs: missing_outputs(&request.outputs),
                });
            }
            Err(ToolchainFailure::Infrastructure(reason)) => {
                drop(build_hold);
                return Err(StageFailure::toolchain(
                    reason,
                    verified_tree,
                    area_use(&builds_area, &build_root_id),
                ));
            }
        };

        let remaining_budget = budget.remaining();
        handle.push_event(
            self.clock.now_unix_ms(),
            RunStreamEventKind::Stage {
                stage: RunStage::Running,
            },
        );
        let command_native = if command_container.is_none() {
            self.native_run_unit(
                exec::container_name(&request.request_id, ContainerPhase::Command),
                &build_root_path,
                &barge,
                &volume,
                None,
            )
        } else {
            Ok(None)
        };
        let outcome = match command_native {
            Ok(native) => exec::run_command_with_redaction(
                &checkout_dir,
                &work_dir,
                &request.command,
                &run_env,
                budget.with_limit(remaining_budget),
                handle.cancel_flag(),
                command_container.as_ref(),
                native.as_ref(),
                None,
                None,
                self.stream_output(handle),
            ),
            Err(reason) => RunOutcome::Infrastructure {
                stage: RunStage::Running,
                reason,
            },
        };

        // Collected before the build hold is released, so no other run can
        // reuse the checkout meanwhile.
        let outputs = collect_outputs(handle.log(), &checkout_dir, request);
        drop(build_hold);
        let area = area_use(&builds_area, &build_root_id);
        Ok(PipelineOutput {
            outcome,
            failed_stage: None,
            tree: verified_tree,
            toolchain,
            area,
            outputs,
        })
    }

    fn resolve_rewrite_hosts(&self, request: &RunStartRequest, phase: RunPhase) -> Vec<String> {
        if !self.relay_git_https_rewrite {
            return Vec::new();
        }
        let mut hosts = if self.git_https_rewrite {
            self.git_https_rewrite_hosts.clone()
        } else {
            Vec::new()
        };
        if request.git_relay_phases.contains(&phase) {
            let relay_hosts = if request.git_relay_hosts.is_empty() {
                default_relay_hosts(&request.repo)
            } else {
                request.git_relay_hosts.clone()
            };
            hosts.extend(relay_hosts);
        }
        hosts
    }

    fn prepare_submodules(
        &self,
        request: &RunStartRequest,
        secrets: &[ResolvedSecret],
        prepared: &PreparedRun<'_>,
        redactor: &SecretRedactor,
        budget: RunBudget<'_>,
        handle: &Arc<RunHandle>,
    ) -> std::result::Result<(MaterializedSubmodules, bool), RunOutcome> {
        if request.submodules != Some(SubmoduleMode::Checkout) {
            return Ok((MaterializedSubmodules::default(), false));
        }

        handle.push_event(
            self.clock.now_unix_ms(),
            RunStreamEventKind::Stage {
                stage: RunStage::Preparing,
            },
        );
        let prepare_hosts = self.resolve_rewrite_hosts(request, RunPhase::Prepare);
        let relay_hook = request
            .git_relay_phases
            .contains(&RunPhase::Prepare)
            .then(|| RelayHook {
                handle: Arc::clone(handle),
                clock: Arc::clone(&self.clock),
                phase: RunPhase::Prepare,
                redactor: redactor.clone(),
            });
        let mut sub_env = prepared.run_env.clone();
        exec::append_git_https_rewrites(&mut sub_env, &prepare_hosts).map_err(|error| {
            RunOutcome::Infrastructure {
                stage: RunStage::Preparing,
                reason: redactor.redact_str(&error.to_string()),
            }
        })?;
        let phase_secrets = PhaseSecrets::prepare(
            &request.request_id,
            RunPhase::Prepare,
            secrets,
            relay_hook,
            &prepared.build_root_path,
            None,
            Arc::clone(&self.audit_log),
        )
        .map_err(|error| RunOutcome::Infrastructure {
            stage: RunStage::Preparing,
            reason: redactor.redact_str(error.message()),
        })?;
        if let Some(cred_socket) = phase_secrets.cred_socket() {
            configure_git_credential_env(&mut sub_env, &self.exec_helper, cred_socket).map_err(
                |error| RunOutcome::Infrastructure {
                    stage: RunStage::Preparing,
                    reason: redactor.redact_str(&error.to_string()),
                },
            )?;
        }
        let outcome = submodules::materialize_submodules(MaterializeConfig {
            barge: &prepared.barge,
            volume: &prepared.volume,
            host: &self.host_env,
            registry: &self.registry,
            source_repo: &request.repo,
            checkout_dir: &prepared.checkout_dir,
            git_env: &sub_env,
            rewrite_hosts: &prepare_hosts,
            max_submodule_bytes: self.max_submodule_bytes,
            budget,
            cancelled: handle.cancel_flag(),
            redactor,
        });
        drop(phase_secrets);
        outcome
            .map(|done| (done, true))
            .map_err(|failure| map_submodule_failure(failure, redactor))
    }

    fn execute_generic_run(
        &self,
        request: &RunStartRequest,
        secrets: Vec<ResolvedSecret>,
        mut prepared: PreparedRun<'_>,
        places: RunPlaces,
        handle: &Arc<RunHandle>,
    ) -> PipelineOutput {
        let budget = RunBudget::start(
            self.clock.as_ref(),
            handle.execution_limit(request.budget_ms),
        );
        let redactor = SecretRedactor::from_secrets(&secrets);
        let (materialized, prepared_stage_emitted, mut submodule_failure) = match self
            .prepare_submodules(request, &secrets, &prepared, &redactor, budget, handle)
        {
            Ok((done, emitted)) => (done, emitted, None),
            Err(outcome) => {
                if let RunOutcome::Infrastructure { ref reason, .. } = outcome {
                    self.stream_output(handle)(
                        RunOutputStream::Stderr,
                        format!("barge: {reason}\n").into_bytes(),
                    );
                }
                (MaterializedSubmodules::default(), true, Some(outcome))
            }
        };
        if submodule_failure.is_none()
            && request.submodules == Some(SubmoduleMode::Checkout)
            && request.cwd.is_some()
        {
            match barge::run::resolve_cwd(&prepared.checkout_dir, request.cwd.as_deref()) {
                Ok(dir) => prepared.work_dir = dir,
                Err(error) => {
                    let reason = redactor.redact_str(&error.to_string());
                    self.stream_output(handle)(
                        RunOutputStream::Stderr,
                        format!("barge: {reason}\n").into_bytes(),
                    );
                    submodule_failure = Some(RunOutcome::Infrastructure {
                        stage: RunStage::Preparing,
                        reason,
                    });
                }
            }
        }

        let extra_mirror_dirs = &materialized.mirror_dirs;
        let run_phase = |stage: RunStage,
                         phase: RunPhase,
                         container_phase: ContainerPhase,
                         argv: &[String],
                         base_env: &BTreeMap<String, String>,
                         offline: bool,
                         emit_stage: bool| {
            let service = handle.phase_service(phase);
            if emit_stage && service.is_none() {
                handle.push_event(
                    self.clock.now_unix_ms(),
                    RunStreamEventKind::Stage { stage },
                );
            }
            let remaining = budget.remaining();
            if handle.cancel_flag().load(Ordering::SeqCst) {
                return RunOutcome::Cancelled;
            }
            if remaining.is_zero() {
                return RunOutcome::BudgetExpired;
            }
            let relay_hook = request
                .git_relay_phases
                .contains(&phase)
                .then(|| RelayHook {
                    handle: Arc::clone(handle),
                    clock: Arc::clone(&self.clock),
                    phase,
                    redactor: redactor.clone(),
                });
            let needs_cred_socket = relay_hook.is_some()
                || secrets.iter().any(|secret| {
                    secret.phases.contains(&phase)
                        && matches!(secret.present, SecretPresentation::Git { .. })
                });
            let shared_dir = if prepared.image.is_some() && needs_cred_socket {
                match transient::shared_socket_dir(&self.host_env) {
                    Ok(dir) => dir,
                    Err(reason) => {
                        return RunOutcome::Infrastructure { stage, reason };
                    }
                }
            } else {
                None
            };
            let phase_secrets = match PhaseSecrets::prepare(
                &request.request_id,
                phase,
                &secrets,
                relay_hook,
                &prepared.build_root_path,
                shared_dir.as_deref(),
                Arc::clone(&self.audit_log),
            ) {
                Ok(guard) => guard,
                Err(error) => {
                    return RunOutcome::Infrastructure {
                        stage,
                        reason: redactor.redact_str(error.message()),
                    };
                }
            };

            let mut phase_env = base_env.clone();
            for (key, value) in &phase_secrets.env {
                phase_env.insert(key.clone(), value.clone());
            }
            // V1 runs receive their operator `git_https_rewrite` entries once in
            // `build_run_env`; V2 runs append per-phase rewrites here so relay hosts
            // stay scoped to relay-enabled phases without doubling GIT_CONFIG_COUNT.
            if !request.version.is_legacy() {
                let rewrite_hosts = self.resolve_rewrite_hosts(request, phase);
                if let Err(error) = exec::append_git_https_rewrites(&mut phase_env, &rewrite_hosts)
                {
                    return RunOutcome::Infrastructure {
                        stage,
                        reason: redactor.redact_str(&error.to_string()),
                    };
                }
            }
            let container = prepared.image.map(|image| ContainerRun {
                image,
                name: exec::container_name(&request.request_id, container_phase),
                host_env: &self.host_env,
                build_root: &prepared.build_root_path,
                storage: ContainerStorage::Generic(&places, &self.mounts),
                offline,
                mirror_dir: prepared.mirror_dir.as_deref(),
                extra_mirror_dirs,
                exec_helper: &self.exec_helper,
                cred_socket: phase_secrets.cred_socket(),
                secrets_dir: phase_secrets.secrets_dir(),
                private: &self.private,
            });
            let native = if container.is_none() {
                match self.native_run_unit(
                    exec::container_name(&request.request_id, container_phase),
                    &prepared.build_root_path,
                    &prepared.barge,
                    &prepared.volume,
                    phase_secrets.cred_socket(),
                ) {
                    Ok(native) => native,
                    Err(reason) => {
                        return RunOutcome::Infrastructure {
                            stage,
                            reason: redactor.redact_str(&reason),
                        };
                    }
                }
            } else {
                None
            };
            if let Some(cred_socket) = phase_secrets.cred_socket() {
                let helper_path = match container.as_ref() {
                    Some(spec) => match exec::prepare_exec_helper(spec) {
                        Ok(path) => path,
                        Err(error) => {
                            return RunOutcome::Infrastructure {
                                stage,
                                reason: redactor.redact_str(error.message()),
                            };
                        }
                    },
                    None => self.exec_helper.clone(),
                };
                if let Err(error) =
                    configure_git_credential_env(&mut phase_env, &helper_path, cred_socket)
                {
                    return RunOutcome::Infrastructure {
                        stage,
                        reason: redactor.redact_str(error.message()),
                    };
                }
            }
            let mut outcome = exec::run_command_with_redaction(
                &prepared.checkout_dir,
                &prepared.work_dir,
                argv,
                &phase_env,
                budget.with_limit(remaining),
                handle.cancel_flag(),
                container.as_ref(),
                native.as_ref(),
                Some(redactor.clone()),
                service,
                self.stream_output(handle),
            );
            // Explicitly drop phase secrets before leaving this phase so files
            // and credential sockets are removed before the next phase starts.
            drop(phase_secrets);
            if let RunOutcome::Infrastructure { stage: failed, .. } = &mut outcome {
                *failed = stage;
            }
            outcome
        };

        let prepare_failure = submodule_failure.or_else(|| {
            request.prepare.as_deref().and_then(|argv| {
                let outcome = run_phase(
                    RunStage::Preparing,
                    RunPhase::Prepare,
                    ContainerPhase::Prepare,
                    argv,
                    &prepared.run_env,
                    false,
                    !prepared_stage_emitted,
                );
                (outcome != RunOutcome::Exited { code: 0 }).then_some(outcome)
            })
        });
        let failed_stage = prepare_failure.as_ref().map(|_| RunStage::Preparing);
        let mut outcome = prepare_failure.unwrap_or_else(|| {
            run_phase(
                RunStage::Running,
                RunPhase::Command,
                ContainerPhase::Command,
                &request.command,
                &prepared.run_env,
                request.command_offline,
                true,
            )
        });
        // Zeroize all decrypted secrets as soon as both phases have ended.
        drop(secrets);

        let outputs = if failed_stage.is_some() {
            missing_outputs(&request.outputs)
        } else {
            collect_outputs(handle.log(), &prepared.checkout_dir, request)
        };
        drop(materialized);
        if let Err(error) = places.scratch.close() {
            let reason = format!("cannot remove run scratch: {error}");
            self.stream_output(handle)(
                RunOutputStream::Stderr,
                format!("barge: {reason}\n").into_bytes(),
            );
            if outcome == (RunOutcome::Exited { code: 0 }) {
                outcome = RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason,
                };
            }
        }
        drop(prepared.build_hold);
        PipelineOutput {
            outcome,
            failed_stage,
            tree: prepared.verified_tree,
            toolchain: None,
            area: area_use(&prepared.builds_area, &prepared.build_root_id),
            outputs,
        }
    }

    fn stream_output(
        &self,
        handle: &Arc<RunHandle>,
    ) -> impl Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static {
        let clock = Arc::clone(&self.clock);
        let handle = Arc::clone(handle);
        move |stream, bytes| handle.output(clock.now_unix_ms(), stream, &bytes)
    }
}

fn configure_git_credential_env(
    env: &mut BTreeMap<String, String>,
    helper_path: &Path,
    cred_socket: &Path,
) -> crate::Result<()> {
    env.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    let helper_cmd = git_credentials::helper_command(helper_path, cred_socket)?;
    exec::append_git_config(
        env,
        &[
            ("credential.helper".to_string(), String::new()),
            ("credential.useHttpPath".to_string(), "true".to_string()),
            ("credential.helper".to_string(), helper_cmd),
        ],
    )?;
    Ok(())
}

fn map_submodule_failure(failure: SubmoduleFailure, redactor: &SecretRedactor) -> RunOutcome {
    match failure {
        SubmoduleFailure::Cancelled => RunOutcome::Cancelled,
        SubmoduleFailure::BudgetExpired => RunOutcome::BudgetExpired,
        SubmoduleFailure::Failed(reason) => RunOutcome::Infrastructure {
            stage: RunStage::Preparing,
            reason: redactor.redact_str(&reason),
        },
    }
}

/// Collects the request's declared outputs from the finished checkout. Without
/// a retained record, nothing can be kept, so they are reported missing.
fn collect_outputs(
    log_writer: &Mutex<Option<LogWriter>>,
    checkout: &Path,
    request: &RunStartRequest,
) -> Vec<OutputRecord> {
    let guard = lock(log_writer);
    match (guard.as_ref(), request.outputs_max_bytes) {
        (Some(writer), Some(total)) => outputs::collect(
            writer.store(),
            writer.request_id(),
            checkout,
            &request.outputs,
            total,
        ),
        _ => missing_outputs(&request.outputs),
    }
}

fn run_error_message(error: RunError) -> String {
    match error {
        RunError::Disabled => "remote runs are disabled".to_string(),
        RunError::BadRequest(msg)
        | RunError::TooLarge(msg)
        | RunError::NotFound(msg)
        | RunError::Conflict { message: msg, .. }
        | RunError::Internal(msg) => msg,
    }
}

fn payload_digest(bytes: &[u8]) -> String {
    format!("sha256:{}", auth::hex(&Sha256::digest(bytes)))
}

fn declare_area(barge: &Barge, volume: &str, name: &str) -> std::result::Result<Area, RunError> {
    barge
        .area(
            AreaSpec::new(AREA_NAMESPACE, name, volume)
                .absent(Absent::Fail)
                .counts_toward_reserve(true),
        )
        .map_err(|error| {
            RunError::Internal(format!(
                "cannot declare Barge area {AREA_NAMESPACE}/{name} on volume {volume:?}: {error}"
            ))
        })
}

fn ensure_adopted_root(
    area: &Area,
    root_id: &str,
    label: &str,
) -> std::result::Result<barge::Root, RunError> {
    match area.resolve(root_id) {
        Ok(root) => return Ok(root),
        Err(error) if error.kind() == BargeErrorKind::NotFound => {}
        Err(error) => {
            return Err(RunError::Internal(format!(
                "cannot resolve root {root_id:?} in area {}: {error}",
                area.key().label()
            )));
        }
    }
    let location = area.location().map_err(|error| {
        RunError::Internal(format!(
            "cannot inspect area {}: {error}",
            area.key().label()
        ))
    })?;
    let Some(area_dir) = location.path() else {
        return Err(RunError::Internal(format!(
            "area {} is unavailable: {location:?}",
            area.key().label()
        )));
    };
    let folder_path = area_dir.join(root_id);
    fs::create_dir_all(&folder_path).map_err(|error| {
        RunError::Internal(format!(
            "cannot create root folder {}: {error}",
            folder_path.display()
        ))
    })?;
    area.adopt_root(root_id, label, root_id).map_err(|error| {
        RunError::Internal(format!(
            "cannot adopt root {root_id:?} in area {}: {error}",
            area.key().label()
        ))
    })
}

fn area_use(area: &Area, root_id: &str) -> Option<AreaUse> {
    let listing = area.list().ok()?;
    let info = listing.get(root_id)?;
    Some(AreaUse {
        id: info.id.clone(),
        bytes: info.bytes,
    })
}

fn validate_request_id(value: &str) -> std::result::Result<(), RunError> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(RunError::BadRequest(format!(
            "invalid request_id {value:?}: expected 1..=64 ASCII letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn validate_repo(value: &str) -> std::result::Result<(), RunError> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(RunError::BadRequest("repo must not be empty".to_string()));
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use barge::testing::TempDir;

    use super::*;
    use crate::power::Clock;
    use crate::runs::transient;

    struct FixedClock;

    impl Clock for FixedClock {
        fn now_unix_ms(&self) -> u64 {
            1_000
        }
    }

    /// A run manager whose host sees the stand-in tools and a state directory.
    fn manager(temp: &TempDir, config: &RunsConfig) -> (RunManager, PathBuf) {
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        fs::create_dir_all(&state).expect("state dir");
        transient::fakes::install(&bin_dir, &state);
        let mut runs = RunManager::new(config, "machine".to_string(), Arc::new(FixedClock))
            .with_state_dir(temp.child("daemon-state"));
        runs.host_env = HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".to_string(),
            transient_units: true,
        };
        (runs, state)
    }

    #[test]
    fn restart_clears_leftover_runs_even_when_image_runs_are_disabled() {
        let temp = TempDir::new("barged-restart-leftovers").expect("temp dir");
        // Runs are off and no image is configured now, yet an earlier daemon, which
        // ran with an image, left a run unit and a labelled container behind.
        let config = RunsConfig {
            enabled: false,
            image: None,
            ..RunsConfig::default()
        };
        let (runs, state) = manager(&temp, &config);
        let marker = temp
            .child("daemon-state")
            .join(transient::PODMAN_USED_MARKER);
        fs::create_dir_all(marker.parent().expect("parent")).expect("state dir");
        fs::write(&marker, "").expect("marker from the earlier daemon");
        fs::write(
            state.join("leftover-units"),
            "barge-run-cmd-old.service loaded active running stale\n",
        )
        .expect("units");
        fs::write(state.join("containers"), "barge-run-cmd-old\n").expect("containers");

        runs.validate_startup().expect("restart with runs disabled");

        let calls = fs::read_to_string(state.join("calls.log")).expect("calls");
        assert!(
            calls.contains("systemctl --user stop barge-run-cmd-old.service"),
            "the earlier run unit must be stopped: {calls}"
        );
        assert!(
            calls.contains("podman rm --force barge-run-cmd-old"),
            "the earlier labelled container must be removed: {calls}"
        );
        assert!(
            !fs::read_to_string(state.join("containers"))
                .unwrap()
                .contains("barge-run-cmd-old"),
            "the earlier container must be gone"
        );
    }

    #[test]
    fn a_prior_podman_run_with_its_tools_gone_refuses_startup() {
        let temp = TempDir::new("barged-prior-run-tools-gone").expect("temp dir");
        let config = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            image: Some("localhost/barge-run:fedora45".to_string()),
            ..RunsConfig::default()
        };
        let (runs, _state) = manager(&temp, &config);
        // An earlier daemon recorded podman use. podman and systemd-run have since
        // left PATH, so the leftover cannot be verified.
        let marker = temp
            .child("daemon-state")
            .join(transient::PODMAN_USED_MARKER);
        fs::create_dir_all(marker.parent().expect("parent")).expect("state dir");
        fs::write(&marker, "").expect("marker");
        let bare = temp.child("bare-path");
        fs::create_dir_all(&bare).expect("bare path");
        let runs = RunManager {
            host_env: HostEnv {
                home: temp.path().to_path_buf(),
                path: bare.display().to_string(),
                user: "tester".to_string(),
                transient_units: true,
            },
            ..runs
        };

        let error = runs
            .validate_startup()
            .expect_err("startup must refuse when the leftover cannot be verified");
        assert!(
            error.message().contains("not found on PATH"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn named_images_are_checked_and_record_podman_use_before_any_run_can_start() {
        let temp = TempDir::new("barged-record-use").expect("temp dir");
        let config = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            images: BTreeMap::from([("custom".into(), "localhost/barge-run:custom".into())]),
            ..RunsConfig::default()
        };
        let (runs, state) = manager(&temp, &config);
        // podman answers the image check; the containers list is empty.
        let marker = temp
            .child("daemon-state")
            .join(transient::PODMAN_USED_MARKER);
        assert!(!marker.exists(), "a fresh install has not run podman");

        runs.validate_startup().expect("startup with named images");

        assert!(
            marker.is_file(),
            "the marker must exist after startup with an image"
        );
        let calls = fs::read_to_string(state.join("calls.log")).unwrap();
        assert!(
            calls.contains("podman image exists localhost/barge-run:custom"),
            "{calls}"
        );

        let podman = temp.child("bin").join("podman");
        fs::write(&podman, "#!/bin/sh\n[ \"$1\" != image ]\n").unwrap();
        let error = runs.validate_startup().unwrap_err();
        assert!(
            error.message().contains("runs.images[\"custom\"]"),
            "{error}"
        );
        assert!(error.message().contains("is missing"), "{error}");
    }

    #[test]
    fn a_fresh_install_starts_with_runs_disabled_even_if_the_user_manager_is_down() {
        let temp = TempDir::new("barged-fresh-startup").expect("temp dir");
        let config = RunsConfig {
            enabled: false,
            image: None,
            ..RunsConfig::default()
        };
        let (runs, state) = manager(&temp, &config);
        // Tools are installed, but the user manager and podman are not running.
        fs::write(state.join("manager-down"), "").expect("manager marker");
        fs::write(state.join("podman-down"), "").expect("podman marker");

        runs.validate_startup()
            .expect("state and power must keep serving on a fresh install");

        assert!(
            !state.join("calls.log").exists(),
            "a fresh install must not call the user manager or podman"
        );
        assert!(
            !temp
                .child("daemon-state")
                .join(transient::PODMAN_USED_MARKER)
                .exists(),
            "no marker without image runs"
        );
    }

    #[test]
    fn map_submodule_failure_preserves_outcomes_and_redacts_secrets() {
        let redactor = SecretRedactor::from_secrets(&[ResolvedSecret {
            name: "tok".into(),
            phases: vec![RunPhase::Prepare],
            present: SecretPresentation::Env("TOK".into()),
            value: zeroize::Zeroizing::new("SUPER_SECRET_VALUE".into()),
        }]);
        assert_eq!(
            map_submodule_failure(SubmoduleFailure::Cancelled, &redactor),
            RunOutcome::Cancelled
        );
        assert_eq!(
            map_submodule_failure(SubmoduleFailure::BudgetExpired, &redactor),
            RunOutcome::BudgetExpired
        );
        assert_eq!(
            map_submodule_failure(
                SubmoduleFailure::Failed("fetch failed: SUPER_SECRET_VALUE".into()),
                &redactor
            ),
            RunOutcome::Infrastructure {
                stage: RunStage::Preparing,
                reason: "fetch failed: [secret:tok]".into(),
            }
        );
    }

    #[test]
    fn resolve_rewrite_hosts_unions_operator_and_relay_hosts() {
        let temp = TempDir::new("barged-rewrite-hosts").expect("temp dir");
        let config = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            git_https_rewrite: Some(true),
            git_https_rewrite_hosts: Some(vec!["corp.example".into()]),
            ..RunsConfig::default()
        };
        let (runs, _state) = manager(&temp, &config);
        let mut req = RunStartRequest::new(
            "rw-1",
            "https://origin.example/org/app.git",
            "0123456789abcdef0123456789abcdef01234567",
            "0123456789abcdef0123456789abcdef01234567",
            vec!["true".into()],
            BTreeMap::new(),
            10_000,
            0,
            barge::run::RunOwner::Worktree("wt".into()),
        );
        req.git_relay_phases = vec![RunPhase::Prepare];
        req.git_relay_hosts = vec!["relay.example".into()];
        assert_eq!(
            runs.resolve_rewrite_hosts(&req, RunPhase::Prepare),
            vec!["corp.example".to_string(), "relay.example".to_string()]
        );
        assert_eq!(
            runs.resolve_rewrite_hosts(&req, RunPhase::Command),
            vec!["corp.example".to_string()]
        );
    }

    #[test]
    fn resolve_rewrite_hosts_defaults_off_for_workstation_except_explicit_or_relay() {
        let temp = TempDir::new("barged-ws-rewrite-hosts").expect("temp dir");
        let base_req = || {
            RunStartRequest::new(
                "rw-ws",
                "ssh://git@origin.example/org/app.git",
                "0123456789abcdef0123456789abcdef01234567",
                "0123456789abcdef0123456789abcdef01234567",
                vec!["true".into()],
                BTreeMap::new(),
                10_000,
                0,
                barge::run::RunOwner::Worktree("wt".into()),
            )
        };

        // Workstation default: no rewrites when relay is off.
        let ws_default = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            ..RunsConfig::default()
        };
        let (runs_default, _) = manager(&temp, &ws_default);
        let req_no_relay = base_req();
        assert!(runs_default
            .resolve_rewrite_hosts(&req_no_relay, RunPhase::Prepare)
            .is_empty());
        assert!(runs_default
            .resolve_rewrite_hosts(&req_no_relay, RunPhase::Command)
            .is_empty());

        // Workstation default with relay enabled: rewrites relay hosts in relay phases only.
        let mut req_with_relay = base_req();
        req_with_relay.git_relay_phases = vec![RunPhase::Prepare];
        req_with_relay.git_relay_hosts = vec!["relay.example".into()];
        assert_eq!(
            runs_default.resolve_rewrite_hosts(&req_with_relay, RunPhase::Prepare),
            vec!["relay.example".to_string()]
        );
        assert!(runs_default
            .resolve_rewrite_hosts(&req_with_relay, RunPhase::Command)
            .is_empty());

        // Workstation explicit opt-in via git_https_rewrite: true.
        let ws_opt_in = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            git_https_rewrite: Some(true),
            ..RunsConfig::default()
        };
        let (runs_opt_in, _) = manager(&temp, &ws_opt_in);
        assert_eq!(
            runs_opt_in.resolve_rewrite_hosts(&req_no_relay, RunPhase::Command),
            vec!["github.com".to_string()]
        );

        // Workstation explicit opt-in via git_https_rewrite_hosts.
        let ws_hosts = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            git_https_rewrite_hosts: Some(vec!["corp.example".into()]),
            ..RunsConfig::default()
        };
        let (runs_hosts, _) = manager(&temp, &ws_hosts);
        assert_eq!(
            runs_hosts.resolve_rewrite_hosts(&req_no_relay, RunPhase::Command),
            vec!["corp.example".to_string()]
        );

        // Workstation explicit false disables all rewrites, including relay hosts.
        let ws_explicit_off = RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            git_https_rewrite: Some(false),
            ..RunsConfig::default()
        };
        let (runs_off, _) = manager(&temp, &ws_explicit_off);
        assert!(runs_off
            .resolve_rewrite_hosts(&req_with_relay, RunPhase::Prepare)
            .is_empty());
    }

    #[test]
    fn workstation_login_ssh_agent_and_home_keys_reach_native_runs() {
        let temp = TempDir::new("barged-ws-ssh-env").expect("temp dir");
        let owner_home = temp.folder("owner-home").expect("home");
        let ssh_dir = owner_home.join(".ssh");
        fs::create_dir_all(&ssh_dir).expect("ssh dir");
        fs::write(ssh_dir.join("id_ed25519"), "fake-key-material\n").expect("key");
        let build_root = temp.folder("build").expect("build");
        let checkout = temp.folder("build/checkout").expect("checkout");

        let host = HostEnv {
            home: owner_home.clone(),
            path: "/usr/bin:/bin".to_string(),
            user: "owner".to_string(),
            transient_units: false,
        };
        let login = LoginEnvironment::default();
        let env = login
            .snapshot_with(RunMode::Workstation, || {
                Ok(BTreeMap::from([(
                    "SSH_AUTH_SOCK".to_string(),
                    "/tmp/owner-ssh-agent.sock".to_string(),
                )]))
            })
            .and_then(|login_vars| {
                exec::build_run_env(
                    &host,
                    login_vars,
                    &BTreeMap::new(),
                    &build_root,
                    None,
                    false,
                    &["github.com".to_string()],
                )
            })
            .expect("build workstation env");

        let output = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&output);
        let outcome = exec::run_command(
            &checkout,
            &[
                "/bin/sh".to_string(),
                "-ec".to_string(),
                r#"
test "$SSH_AUTH_SOCK" = "/tmp/owner-ssh-agent.sock"
test "$CARGO_NET_GIT_FETCH_WITH_CLI" = "true"
test -r "$HOME/.ssh/id_ed25519"
test "${GIT_CONFIG_COUNT-unset}" = "unset"
printf 'ssh-ok\n'
"#
                .to_string(),
            ],
            &env,
            Duration::from_secs(5),
            &Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            move |_stream, bytes| lock(&captured).extend_from_slice(&bytes),
        );
        assert_eq!(outcome, RunOutcome::Exited { code: 0 });
        assert_eq!(String::from_utf8_lossy(&lock(&output)), "ssh-ok\n");
    }
}
