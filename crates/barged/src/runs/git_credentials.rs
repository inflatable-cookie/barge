//! Per-phase secret presentation (`env`, `file`, `git`), on-demand Git
//! credential relay server, `git credential` helper CLI, audit logging and
//! streaming secret redaction.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use barge::run::RunPhase;
use barge_machine::{base64, ResolvedSecret, SecretPresentation};
use zeroize::Zeroizing;

use crate::runs::registry::RunHandle;
use crate::{Clock, Error, Result};

/// Internal subcommand invoked by Git as `credential.helper`.
pub const GIT_CREDENTIAL_SUBCOMMAND: &str = "__git-credential";

const MAX_CREDENTIAL_REQUEST_BYTES: usize = 16 * 1024;
const MAX_SOCKET_PATH_BYTES: usize = 96;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(35);
const RELAY_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

static CRED_SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);
static SECRETS_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Callback receiving journal audit lines (defaults to `eprintln!`).
pub type AuditLogger = Arc<dyn Fn(&str) + Send + Sync>;

/// Default journal audit logger writing lines to `barged`'s stderr.
pub(crate) fn default_audit_logger() -> AuditLogger {
    Arc::new(|line| eprintln!("{line}"))
}

/// Return the effective UID of the current `barged` process.
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid()` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Parsed fields of a Git credential helper `get` request.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CredentialRequest {
    pub(crate) protocol: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) url: Option<String>,
}

pub(crate) fn parse_credential_request(input: &[u8]) -> CredentialRequest {
    let mut req = CredentialRequest::default();
    let text = String::from_utf8_lossy(input);
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "protocol" => req.protocol = Some(value.to_string()),
            "host" => req.host = Some(value.to_string()),
            "path" => req.path = Some(value.to_string()),
            "url" => req.url = Some(value.to_string()),
            _ => {}
        }
    }
    if (req.protocol.is_none() || req.host.is_none() || req.path.is_none()) && req.url.is_some() {
        if let Some(url) = req.url.as_deref() {
            if let Some((proto, rest)) = url.split_once("://") {
                if req.protocol.is_none() {
                    req.protocol = Some(proto.to_string());
                }
                let (host, path) = match rest.split_once('/') {
                    Some((h, p)) => (h, Some(p)),
                    None => (rest, None),
                };
                if req.host.is_none() && !host.is_empty() {
                    req.host = Some(host.to_string());
                }
                if req.path.is_none() {
                    if let Some(p) = path.filter(|p| !p.is_empty()) {
                        req.path = Some(p.to_string());
                    }
                }
            }
        }
    }
    req
}

/// Format the `credential.helper` value invoking `exec_helper` against `sock_path`.
pub(crate) fn helper_command(exec_helper: &Path, sock_path: &Path) -> Result<String> {
    let helper_q = shell_single_quote(&exec_helper.to_string_lossy())?;
    let sock_q = shell_single_quote(&sock_path.to_string_lossy())?;
    Ok(format!("!{helper_q} {GIT_CREDENTIAL_SUBCOMMAND} {sock_q}"))
}

fn shell_single_quote(value: &str) -> Result<String> {
    if value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return Err(Error::new(
            "credential helper path contains an invalid control character",
        ));
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    Ok(out)
}

pub(crate) fn sanitize_for_log(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Host/macOS CLI implementation of `barged __git-credential <sock_path> <op>`.
pub fn run_git_credential_cli(arguments: &[String]) -> ExitCode {
    let Some(sock_path) = arguments.first() else {
        let _ = writeln!(io::stdout(), "quit=1");
        return ExitCode::from(1);
    };
    let op = arguments.get(1).map(String::as_str).unwrap_or("");
    if op != "get" {
        return ExitCode::SUCCESS;
    }

    let mut input = Vec::new();
    if io::stdin()
        .lock()
        .take(MAX_CREDENTIAL_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .is_err()
        || input.len() > MAX_CREDENTIAL_REQUEST_BYTES
    {
        let _ = writeln!(io::stdout(), "quit=1");
        return ExitCode::from(1);
    }

    let mut stream = match UnixStream::connect(sock_path) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = writeln!(io::stdout(), "quit=1");
            let _ = writeln!(
                io::stderr(),
                "barged git credential helper cannot connect to socket: {error}"
            );
            return ExitCode::from(1);
        }
    };
    if stream.write_all(&input).is_err() || stream.shutdown(Shutdown::Write).is_err() {
        let _ = writeln!(io::stdout(), "quit=1");
        return ExitCode::from(1);
    }

    let mut response = Vec::new();
    if stream.read_to_end(&mut response).is_err() {
        let _ = writeln!(io::stdout(), "quit=1");
        return ExitCode::from(1);
    }
    if io::stdout().lock().write_all(&response).is_err() {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// A named `git` secret granted to one phase.
#[derive(Clone)]
pub(crate) struct PhaseGitSecret {
    name: String,
    host: String,
    paths: Vec<String>,
    value: Zeroizing<String>,
}

impl fmt::Debug for PhaseGitSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhaseGitSecret")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

impl PhaseGitSecret {
    fn matches(&self, protocol: &str, host: &str, raw_path: &str) -> bool {
        if !protocol.eq_ignore_ascii_case("https") || !host.eq_ignore_ascii_case(&self.host) {
            return false;
        }
        let Some(norm_path) = normalize_git_path(raw_path) else {
            return false;
        };
        self.paths
            .iter()
            .any(|prefix| path_matches_prefix(&norm_path, prefix))
    }
}

fn normalize_git_path(raw: &str) -> Option<String> {
    let trimmed = raw.strip_prefix('/').unwrap_or(raw);
    if trimmed.is_empty()
        || trimmed.chars().any(|ch| ch.is_whitespace() || ch == '\0')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if without_git.is_empty() {
        return None;
    }
    Some(without_git.to_ascii_lowercase())
}

pub(crate) fn path_matches_prefix(normalized_path: &str, raw_prefix: &str) -> bool {
    let trimmed = raw_prefix.strip_prefix('/').unwrap_or(raw_prefix);
    let clean = trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if clean.is_empty() {
        return false;
    }
    if clean.ends_with('/') {
        normalized_path.starts_with(&clean)
    } else {
        normalized_path == clean
            || normalized_path
                .strip_prefix(&clean)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Optional on-demand relay hook into the active [`RunHandle`].
pub(crate) struct RelayHook {
    pub(crate) handle: Arc<RunHandle>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) phase: RunPhase,
    pub(crate) redactor: SecretRedactor,
}

/// Ephemeral host-side Unix socket server answering `git credential` requests
/// for one run phase (named `git` secrets and/or on-demand initiator relay).
pub(crate) struct GitCredentialServer {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for GitCredentialServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitCredentialServer")
            .field("sock_path", &self.sock_path)
            .finish_non_exhaustive()
    }
}

impl GitCredentialServer {
    pub(crate) fn start(
        request_id: String,
        git_secrets: Vec<PhaseGitSecret>,
        relay: Option<RelayHook>,
        build_root: &Path,
        shared_dir: Option<&Path>,
        audit_log: AuditLogger,
    ) -> Result<Self> {
        let sock_path = choose_cred_socket_path(build_root, shared_dir)?;
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                Error::new(format!(
                    "cannot create credential socket directory {}: {error}",
                    parent.display()
                ))
            })?;
        }
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).map_err(|error| {
            Error::new(format!(
                "cannot bind credential socket {}: {error}",
                sock_path.display()
            ))
        })?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            let _ = fs::remove_file(&sock_path);
            Error::new(format!(
                "cannot set permissions on credential socket {}: {error}",
                sock_path.display()
            ))
        })?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let git_secrets = Arc::new(git_secrets);
        let relay = relay.map(Arc::new);
        let request_id = Arc::new(request_id);
        let thread = thread::spawn(move || {
            let mut handlers: Vec<JoinHandle<()>> = Vec::new();
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                let request_id = Arc::clone(&request_id);
                let git_secrets = Arc::clone(&git_secrets);
                let relay = relay.as_ref().map(Arc::clone);
                let audit_log = Arc::clone(&audit_log);
                handlers.push(thread::spawn(move || {
                    handle_credential_connection(
                        &mut stream,
                        &request_id,
                        &git_secrets,
                        relay.as_deref(),
                        &audit_log,
                    );
                }));
            }
            for handler in handlers {
                let _ = handler.join();
            }
        });

        Ok(Self {
            sock_path,
            stop,
            thread: Some(thread),
        })
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.sock_path
    }
}

impl Drop for GitCredentialServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn handle_credential_connection(
    stream: &mut UnixStream,
    request_id: &str,
    git_secrets: &[PhaseGitSecret],
    relay: Option<&RelayHook>,
    audit_log: &AuditLogger,
) {
    let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));

    let mut buf = Vec::new();
    let read_res = stream
        .take(MAX_CREDENTIAL_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut buf);
    let too_large = buf.len() > MAX_CREDENTIAL_REQUEST_BYTES;
    if read_res.is_err() || too_large {
        audit_log(&format!(
            "barged: git credential run={request_id} decision=refused reason={:?}",
            if too_large {
                "credential request too large"
            } else {
                "cannot read credential request"
            }
        ));
        let _ = stream.write_all(b"quit=1\n");
        let _ = stream.flush();
        return;
    }
    if buf.is_empty() {
        return;
    }

    let parsed = parse_credential_request(&buf);
    let protocol = parsed.protocol.as_deref().unwrap_or("");
    let host = parsed.host.as_deref().unwrap_or("");
    let raw_path = parsed.path.as_deref().unwrap_or("");
    let safe_host = sanitize_for_log(host);
    let safe_path = sanitize_for_log(raw_path);

    // 1. Check named git secrets granted to this phase first.
    if let Some(secret) = git_secrets
        .iter()
        .find(|secret| secret.matches(protocol, host, raw_path))
    {
        audit_log(&format!(
            "barged: git credential run={request_id} secret={} host={safe_host} path={safe_path} decision=allowed",
            secret.name
        ));
        let payload = Zeroizing::new(format!(
            "username=x-access-token\npassword={}\n",
            secret.value.as_str()
        ));
        let _ = stream.write_all(payload.as_bytes());
        let _ = stream.flush();
        return;
    }

    // 2. Fall back to on-demand initiator relay when enabled for this phase.
    if let Some(relay) = relay {
        match relay.handle.request_git_credential(
            relay.clock.now_unix_ms(),
            relay.phase,
            protocol.to_owned(),
            host.to_owned(),
            parsed.path.clone(),
            RELAY_WAIT_TIMEOUT,
        ) {
            Ok(cred) => {
                relay
                    .redactor
                    .add_secret("git-relay", cred.password.as_str());
                audit_log(&format!(
                    "barged: git credential relay run={request_id} host={safe_host} path={safe_path} decision=allowed"
                ));
                let payload = Zeroizing::new(format!(
                    "username={}\npassword={}\n",
                    cred.username.as_str(),
                    cred.password.as_str()
                ));
                let _ = stream.write_all(payload.as_bytes());
                let _ = stream.flush();
                return;
            }
            Err(reason) => {
                let safe_reason = sanitize_for_log(&reason);
                audit_log(&format!(
                    "barged: git credential relay run={request_id} host={safe_host} path={safe_path} decision=refused reason={safe_reason:?}"
                ));
                let _ = stream.write_all(b"quit=1\n");
                let _ = stream.flush();
                return;
            }
        }
    }

    audit_log(&format!(
        "barged: git credential run={request_id} host={safe_host} path={safe_path} decision=refused reason=\"no matching git secret\""
    ));
    let _ = stream.write_all(b"quit=1\n");
    let _ = stream.flush();
}

/// Presented secrets for a single run phase. Dropping this guard removes any
/// `0600` secret files, removes the private runtime dir, and stops/unlinks the
/// credential Unix socket.
pub(crate) struct PhaseSecrets {
    pub(crate) env: BTreeMap<String, String>,
    secrets_dir: Option<PathBuf>,
    written_files: Vec<PathBuf>,
    pub(crate) cred_server: Option<GitCredentialServer>,
}

impl fmt::Debug for PhaseSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhaseSecrets")
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("secrets_dir", &self.secrets_dir)
            .field("has_cred_server", &self.cred_server.is_some())
            .finish()
    }
}

impl PhaseSecrets {
    /// Materialize secrets granted to `phase` and start a [`GitCredentialServer`]
    /// if any `git` secret or the Git credential relay is active for `phase`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        request_id: &str,
        phase: RunPhase,
        all_secrets: &[ResolvedSecret],
        relay: Option<RelayHook>,
        build_root: &Path,
        shared_dir: Option<&Path>,
        audit_log: AuditLogger,
    ) -> Result<Self> {
        let mut env = BTreeMap::new();
        let mut file_secrets: Vec<(&str, &str)> = Vec::new();
        let mut git_secrets: Vec<PhaseGitSecret> = Vec::new();

        for secret in all_secrets {
            if !secret.phases.contains(&phase) {
                continue;
            }
            match &secret.present {
                SecretPresentation::Env(var) => {
                    env.insert(var.clone(), secret.value.as_str().to_owned());
                }
                SecretPresentation::File(name) => {
                    file_secrets.push((name.as_str(), secret.value.as_str()));
                }
                SecretPresentation::Git { host, paths } => {
                    git_secrets.push(PhaseGitSecret {
                        name: secret.name.clone(),
                        host: host.clone(),
                        paths: paths.clone(),
                        value: secret.value.clone(),
                    });
                }
            }
        }

        let mut guard = Self {
            env,
            secrets_dir: None,
            written_files: Vec::new(),
            cred_server: None,
        };

        if !file_secrets.is_empty() {
            let dir = create_phase_secrets_dir(build_root, shared_dir)?;
            guard.secrets_dir = Some(dir.clone());
            for (name, value) in file_secrets {
                let path = dir.join(name);
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)
                    .map_err(|error| {
                        Error::new(format!(
                            "cannot create secret file {}: {error}",
                            path.display()
                        ))
                    })?;
                file.write_all(value.as_bytes()).map_err(|error| {
                    Error::new(format!(
                        "cannot write secret file {}: {error}",
                        path.display()
                    ))
                })?;
                guard.written_files.push(path.clone());
                guard.env.insert(
                    format!("BARGE_SECRET_{name}_FILE"),
                    path.to_string_lossy().into_owned(),
                );
            }
        }

        if !git_secrets.is_empty() || relay.is_some() {
            let server = GitCredentialServer::start(
                request_id.to_owned(),
                git_secrets,
                relay,
                build_root,
                shared_dir,
                audit_log,
            )?;
            guard.cred_server = Some(server);
        }

        Ok(guard)
    }

    pub(crate) fn secrets_dir(&self) -> Option<&Path> {
        self.secrets_dir.as_deref()
    }

    pub(crate) fn cred_socket(&self) -> Option<&Path> {
        self.cred_server
            .as_ref()
            .map(GitCredentialServer::socket_path)
    }
}

impl Drop for PhaseSecrets {
    fn drop(&mut self) {
        self.cred_server.take();
        for path in self.written_files.drain(..) {
            // Best-effort overwrite before unlink so bytes don't linger in tmpfs/disk.
            if let Ok(meta) = fs::metadata(&path) {
                let zeros = vec![0_u8; meta.len().min(64 * 1024) as usize];
                if let Ok(mut file) = OpenOptions::new().write(true).open(&path) {
                    let _ = file.write_all(&zeros);
                }
            }
            let _ = fs::remove_file(&path);
        }
        if let Some(dir) = self.secrets_dir.take() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn create_phase_secrets_dir(build_root: &Path, shared_dir: Option<&Path>) -> Result<PathBuf> {
    let seq = SECRETS_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("barge-sec-{}-{seq}", std::process::id());
    let base = choose_secrets_parent_dir(build_root, shared_dir);
    fs::create_dir_all(&base).map_err(|error| {
        Error::new(format!(
            "cannot create secrets parent directory {}: {error}",
            base.display()
        ))
    })?;
    let dir = base.join(name);
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|error| {
            Error::new(format!(
                "cannot create phase secrets directory {}: {error}",
                dir.display()
            ))
        })?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Ok(dir)
}

fn choose_secrets_parent_dir(build_root: &Path, shared_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = shared_dir {
        return dir.to_path_buf();
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(xdg);
        if path.is_dir() {
            return path;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            return shm.to_path_buf();
        }
    }
    build_root.join(".barge-secrets")
}

fn choose_cred_socket_path(build_root: &Path, shared_dir: Option<&Path>) -> Result<PathBuf> {
    let seq = CRED_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
    let status_dir = build_root.join(".barge-status");
    let candidate = status_dir.join(format!("c-{seq}.sock"));
    if candidate.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        fs::create_dir_all(&status_dir).map_err(|error| {
            Error::new(format!(
                "cannot create container status dir {}: {error}",
                status_dir.display()
            ))
        })?;
        let _ = fs::set_permissions(&status_dir, fs::Permissions::from_mode(0o700));
        return Ok(candidate);
    }
    let file_name = format!("bc-{}-{seq}.sock", std::process::id());
    if let Some(dir) = shared_dir {
        let shared = dir.join(&file_name);
        if shared.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
            return Ok(shared);
        }
        return Err(Error::new(format!(
            "credential socket path under {} exceeds the Unix socket path limit",
            dir.display()
        )));
    }
    let tmp_candidate = std::env::temp_dir().join(&file_name);
    if tmp_candidate.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return Ok(tmp_candidate);
    }
    let fallback = PathBuf::from("/tmp").join(file_name);
    if fallback.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return Ok(fallback);
    }
    Err(Error::new(
        "cannot construct a Unix socket path within sun_path limit",
    ))
}

#[derive(Clone)]
struct RedactRule {
    needle: Zeroizing<Vec<u8>>,
    replacement: Vec<u8>,
}

/// Thread-safe set of secret values (raw and base64) to redact from streamed
/// and retained run output as `[secret:NAME]`.
#[derive(Clone, Default)]
pub(crate) struct SecretRedactor {
    rules: Arc<Mutex<Vec<RedactRule>>>,
}

impl fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        f.debug_struct("SecretRedactor")
            .field("rule_count", &count)
            .finish()
    }
}

impl SecretRedactor {
    /// Build a redactor pre-populated with all named secrets for a run.
    pub(crate) fn from_secrets(secrets: &[ResolvedSecret]) -> Self {
        let redactor = Self::default();
        for secret in secrets {
            redactor.add_secret(&secret.name, secret.value.as_str());
        }
        redactor
    }

    /// Register `value` (and its base64 forms) to be replaced with `[secret:<name>]`.
    pub(crate) fn add_secret(&self, name: &str, value: &str) {
        if value.is_empty() {
            return;
        }
        let replacement = format!("[secret:{name}]").into_bytes();
        let mut needles: Vec<Vec<u8>> = vec![value.as_bytes().to_vec()];
        let b64 = base64::encode(value.as_bytes());
        if !b64.is_empty() {
            let trimmed = b64.trim_end_matches('=');
            if !trimmed.is_empty() && trimmed != b64 {
                needles.push(trimmed.as_bytes().to_vec());
            }
            needles.push(b64.into_bytes());
        }
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        for needle in needles {
            if !rules.iter().any(|existing| *existing.needle == needle) {
                rules.push(RedactRule {
                    needle: Zeroizing::new(needle),
                    replacement: replacement.clone(),
                });
            }
        }
        // Match longest needles first so a shorter substring never preempts a longer match.
        rules.sort_by_key(|a| std::cmp::Reverse(a.needle.len()));
    }

    pub(crate) fn redact_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        let rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        apply_rules(bytes, &rules)
    }

    pub(crate) fn redact_str(&self, text: &str) -> String {
        let redacted = self.redact_bytes(text.as_bytes());
        String::from_utf8_lossy(&redacted).into_owned()
    }

    pub(crate) fn stream(&self) -> StreamRedactor {
        StreamRedactor {
            redactor: self.clone(),
            carry: Vec::new(),
        }
    }
}

/// Streaming byte redactor that catches secrets split across pipe read chunks.
#[derive(Debug)]
pub(crate) struct StreamRedactor {
    redactor: SecretRedactor,
    carry: Vec<u8>,
}

impl StreamRedactor {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let rules = self
            .redactor
            .rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if rules.is_empty() {
            if self.carry.is_empty() {
                return chunk.to_vec();
            }
            let mut out = std::mem::take(&mut self.carry);
            out.extend_from_slice(chunk);
            return out;
        }
        self.carry.extend_from_slice(chunk);
        let replaced = apply_rules(&self.carry, &rules);
        let hold = longest_any_prefix_suffix(&replaced, &rules);
        let emit_len = replaced.len() - hold;
        let emitted = replaced[..emit_len].to_vec();
        self.carry = replaced[emit_len..].to_vec();
        emitted
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        let rules = self
            .redactor
            .rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if rules.is_empty() {
            return self.carry;
        }
        apply_rules(&self.carry, &rules)
    }
}

fn apply_rules(bytes: &[u8], rules: &[RedactRule]) -> Vec<u8> {
    if rules.is_empty() || bytes.is_empty() {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        let mut matched = false;
        for rule in rules {
            let n = rule.needle.len();
            if n > 0 && idx + n <= bytes.len() && &bytes[idx..idx + n] == rule.needle.as_slice() {
                out.extend_from_slice(&rule.replacement);
                idx += n;
                matched = true;
                break;
            }
        }
        if !matched {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    out
}

fn longest_any_prefix_suffix(haystack: &[u8], rules: &[RedactRule]) -> usize {
    let mut best = 0;
    for rule in rules {
        let max_len = rule.needle.len().saturating_sub(1).min(haystack.len());
        if max_len <= best {
            continue;
        }
        for len in (best + 1..=max_len).rev() {
            if haystack[haystack.len() - len..] == rule.needle[..len] {
                best = len;
                break;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redactor_replaces_raw_and_base64_across_chunk_boundaries() {
        let secret = "s3cr3t-sentinel-token-42";
        let b64 = base64::encode(secret.as_bytes());
        let redactor = SecretRedactor::default();
        redactor.add_secret("api_key", secret);

        let full = format!("raw={secret} b64={b64} end");
        let mut stream = redactor.stream();
        let mut out = Vec::new();
        for chunk in full.as_bytes().chunks(5) {
            out.extend_from_slice(&stream.push(chunk));
        }
        out.extend_from_slice(&stream.finish());
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "raw=[secret:api_key] b64=[secret:api_key] end");
        assert!(!text.contains(secret));
        assert!(!text.contains(&b64));
    }

    #[test]
    fn git_path_prefix_matching_blocks_prefix_confusion() {
        assert!(path_matches_prefix(
            "inflatable-cookie/praxis",
            "inflatable-cookie/praxis"
        ));
        assert!(path_matches_prefix(
            "inflatable-cookie/praxis",
            "inflatable-cookie/praxis.git"
        ));
        assert!(path_matches_prefix(
            "inflatable-cookie/praxis",
            "inflatable-cookie/"
        ));
        assert!(!path_matches_prefix(
            "inflatable-cookie/praxis-evil",
            "inflatable-cookie/praxis"
        ));
        assert!(!path_matches_prefix(
            "other-org/praxis",
            "inflatable-cookie/praxis"
        ));
    }
}
