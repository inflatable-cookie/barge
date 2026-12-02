//! Fetch-phase-only Git credentials: strict `0600` token file validation,
//! ephemeral Unix-socket credential server, `git credential` protocol helper,
//! repository allowlist enforcement, journal audit logging and token scrubbing.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::config::GitCredentialsConfig;
use crate::{Error, Result};

/// Internal subcommand invoked by Git as `credential.helper` during the
/// `Fetching` stage.
pub const GIT_CREDENTIAL_SUBCOMMAND: &str = "__git-credential";

const MAX_TOKEN_FILE_BYTES: u64 = 64 * 1024;
const MAX_CREDENTIAL_REQUEST_BYTES: usize = 16 * 1024;
const MAX_SOCKET_PATH_BYTES: usize = 96;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);
const REDACTED_MARKER: &[u8] = b"[REDACTED]";

static CRED_SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);

/// Callback receiving journal audit lines (defaults to `eprintln!`).
pub type AuditLogger = Arc<dyn Fn(&str) + Send + Sync>;

/// Default journal audit logger writing lines to `barged`'s stderr.
pub(crate) fn default_audit_logger() -> AuditLogger {
    Arc::new(|line| eprintln!("{line}"))
}

/// Validated token held only in memory for one fetch phase; never printed in `Debug`.
#[derive(Clone)]
pub(crate) struct SecretToken(String);

impl SecretToken {
    #[cfg(test)]
    pub(crate) fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(<redacted>)")
    }
}

/// Startup-validated credential policy (without holding the raw token in memory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitCredentialsPolicy {
    pub(crate) token_file: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) repositories: Vec<String>,
    pub(crate) expected_uid: u32,
}

/// Return the effective UID of the current `barged` process.
pub(crate) fn current_euid() -> u32 {
    // SAFETY: `geteuid()` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Resolve and validate `runs.git_credentials` against `barged`'s config
/// directory, ownership (`expected_uid`), mode (`0600`) and non-empty token.
pub(crate) fn resolve_and_validate(
    config: &GitCredentialsConfig,
    config_dir: Option<&Path>,
    home: &Path,
    expected_uid: u32,
) -> Result<GitCredentialsPolicy> {
    let Some(config_dir) = config_dir else {
        return Err(Error::new(
            "barged config directory is unknown; cannot verify token_file containment",
        ));
    };
    let canon_config_dir = fs::canonicalize(config_dir).map_err(|error| {
        Error::new(format!(
            "cannot resolve barged config directory {}: {error}",
            config_dir.display()
        ))
    })?;

    let resolved_token_file = resolve_token_path(&config.token_file, config_dir, home);
    let policy = GitCredentialsPolicy {
        token_file: resolved_token_file,
        config_dir: canon_config_dir,
        repositories: config.repositories.clone(),
        expected_uid,
    };
    let _ = read_validated_token(&policy)?;
    Ok(policy)
}

fn resolve_token_path(raw: &Path, config_dir: &Path, home: &Path) -> PathBuf {
    if let Ok(rest) = raw.strip_prefix("~") {
        home.join(rest)
    } else if raw.is_relative() {
        config_dir.join(raw)
    } else {
        raw.to_path_buf()
    }
}

/// Re-validate containment, non-symlink, `0600` mode, owner UID and contents
/// via `O_NOFOLLOW` + `fstat` before reading the token for one fetch phase.
pub(crate) fn read_validated_token(policy: &GitCredentialsPolicy) -> Result<SecretToken> {
    let link_meta = fs::symlink_metadata(&policy.token_file).map_err(|error| {
        Error::new(format!(
            "cannot inspect token_file {}: {error}",
            policy.token_file.display()
        ))
    })?;
    if link_meta.file_type().is_symlink() {
        return Err(Error::new(format!(
            "token_file {} must not be a symlink",
            policy.token_file.display()
        )));
    }
    if !link_meta.file_type().is_file() {
        return Err(Error::new(format!(
            "token_file {} must be a regular file",
            policy.token_file.display()
        )));
    }

    let canon_file = fs::canonicalize(&policy.token_file).map_err(|error| {
        Error::new(format!(
            "cannot resolve token_file {}: {error}",
            policy.token_file.display()
        ))
    })?;
    if canon_file == policy.config_dir || !canon_file.starts_with(&policy.config_dir) {
        return Err(Error::new(format!(
            "token_file {} must be inside barged config directory {}",
            policy.token_file.display(),
            policy.config_dir.display()
        )));
    }

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&policy.token_file)
        .map_err(|error| {
            Error::new(format!(
                "cannot open token_file {}: {error}",
                policy.token_file.display()
            ))
        })?;
    let meta = file.metadata().map_err(|error| {
        Error::new(format!(
            "cannot stat open token_file {}: {error}",
            policy.token_file.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(Error::new(format!(
            "token_file {} must be a regular file",
            policy.token_file.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode != 0o600 {
        return Err(Error::new(format!(
            "token_file {} has mode {:04o}; expected 0600",
            policy.token_file.display(),
            mode
        )));
    }
    if meta.uid() != policy.expected_uid {
        return Err(Error::new(format!(
            "token_file {} is owned by uid {}; expected uid {}",
            policy.token_file.display(),
            meta.uid(),
            policy.expected_uid
        )));
    }
    if meta.len() > MAX_TOKEN_FILE_BYTES {
        return Err(Error::new(format!(
            "token_file {} exceeds maximum allowed size ({MAX_TOKEN_FILE_BYTES} bytes)",
            policy.token_file.display()
        )));
    }

    let mut raw = Vec::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|error| {
            Error::new(format!(
                "cannot read token_file {}: {error}",
                policy.token_file.display()
            ))
        })?;
    if raw.len() as u64 > MAX_TOKEN_FILE_BYTES {
        return Err(Error::new(format!(
            "token_file {} exceeds maximum allowed size ({MAX_TOKEN_FILE_BYTES} bytes)",
            policy.token_file.display()
        )));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        Error::new(format!(
            "token_file {} must be valid UTF-8",
            policy.token_file.display()
        ))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Error::new(format!(
            "token_file {} is empty",
            policy.token_file.display()
        )));
    }
    if trimmed.contains(['\n', '\r', '\0']) {
        return Err(Error::new(format!(
            "token_file {} must contain a single-line token without NUL or newline characters",
            policy.token_file.display()
        )));
    }

    Ok(SecretToken(trimmed.to_string()))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CredentialRequest {
    pub(crate) protocol: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) path: Option<String>,
    pub(crate) url: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CredentialDecision {
    Allowed { repo: String },
    Refused { repo: String, reason: &'static str },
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

pub(crate) fn evaluate_credential_request(
    req: &CredentialRequest,
    repositories: &[String],
) -> CredentialDecision {
    let protocol = req.protocol.as_deref().unwrap_or("");
    let host = req.host.as_deref().unwrap_or("");
    let raw_path = req.path.as_deref().unwrap_or("");
    let display_repo = sanitize_for_log(&format_display_repo(protocol, host, raw_path));

    if !protocol.eq_ignore_ascii_case("https") {
        return CredentialDecision::Refused {
            repo: display_repo,
            reason: "only https protocol is allowed",
        };
    }
    if !host.eq_ignore_ascii_case("github.com") {
        return CredentialDecision::Refused {
            repo: display_repo,
            reason: "only github.com host is allowed",
        };
    }
    let Some(slug) = normalize_github_repo_path(raw_path) else {
        return CredentialDecision::Refused {
            repo: display_repo,
            reason: "path must name <owner>/<repo>",
        };
    };

    let matched = repositories.iter().any(|allowed| {
        let clean = allowed.strip_suffix(".git").unwrap_or(allowed.as_str());
        clean.eq_ignore_ascii_case(&slug)
    });
    if matched {
        CredentialDecision::Allowed { repo: slug }
    } else {
        CredentialDecision::Refused {
            repo: slug,
            reason: "repository is not allowlisted",
        }
    }
}

fn normalize_github_repo_path(raw: &str) -> Option<String> {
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
    let (owner, repo) = without_git.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') || owner == "." || repo == "." {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn format_display_repo(protocol: &str, host: &str, path: &str) -> String {
    let clean_path = path.strip_prefix('/').unwrap_or(path);
    match (protocol.is_empty(), host.is_empty(), clean_path.is_empty()) {
        (false, false, false) => format!("{protocol}://{host}/{clean_path}"),
        (false, false, true) => format!("{protocol}://{host}"),
        (_, false, false) => format!("{host}/{clean_path}"),
        (_, false, true) => host.to_string(),
        (_, true, false) => clean_path.to_string(),
        (false, true, true) => format!("{protocol}://<missing-host>"),
        (true, true, true) => "<unspecified>".to_string(),
    }
}

fn sanitize_for_log(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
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

/// Ephemeral host-side Unix socket server answering `git credential` requests
/// for a single run's `Fetching` stage.
pub(crate) struct CredentialServer {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for CredentialServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialServer")
            .field("sock_path", &self.sock_path)
            .finish_non_exhaustive()
    }
}

impl CredentialServer {
    /// Start the relay. `shared_dir` is given when podman runs in the user
    /// manager's namespace: the socket must then sit where that namespace sees
    /// it, not in this daemon's private `/tmp`.
    pub(crate) fn start(
        request_id: String,
        token: SecretToken,
        repositories: Vec<String>,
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
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    break;
                };
                handle_credential_connection(
                    &mut stream,
                    &request_id,
                    &token,
                    &repositories,
                    &audit_log,
                );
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

impl Drop for CredentialServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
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
        // Podman runs in the user manager's namespace, where `/tmp` is not this
        // daemon's `/tmp`. Only the shared directory is safe here.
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

fn handle_credential_connection(
    stream: &mut UnixStream,
    request_id: &str,
    token: &SecretToken,
    repositories: &[String],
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
        let decision = CredentialDecision::Refused {
            repo: "<invalid>".to_string(),
            reason: if too_large {
                "credential request too large"
            } else {
                "cannot read credential request"
            },
        };
        write_decision_and_audit(stream, request_id, token, &decision, audit_log);
        return;
    }
    if buf.is_empty() {
        return;
    }

    let parsed = parse_credential_request(&buf);
    let decision = evaluate_credential_request(&parsed, repositories);
    write_decision_and_audit(stream, request_id, token, &decision, audit_log);
}

fn write_decision_and_audit(
    stream: &mut UnixStream,
    request_id: &str,
    token: &SecretToken,
    decision: &CredentialDecision,
    audit_log: &AuditLogger,
) {
    match decision {
        CredentialDecision::Allowed { repo } => {
            audit_log(&format!(
                "barged: git credential run={request_id} repo={repo} decision=allowed"
            ));
            let payload = format!("username=x-access-token\npassword={}\n", token.as_str());
            let _ = stream.write_all(payload.as_bytes());
        }
        CredentialDecision::Refused { repo, reason } => {
            audit_log(&format!(
                "barged: git credential run={request_id} repo={repo} decision=refused reason={reason:?}"
            ));
            let _ = stream.write_all(b"quit=1\n");
        }
    }
    let _ = stream.flush();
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

/// Streaming byte scrubber that redacts `token` even when split across read chunks.
#[derive(Debug)]
pub(crate) struct TokenScrubber {
    token: Vec<u8>,
    carry: Vec<u8>,
}

impl TokenScrubber {
    pub(crate) fn new(token: &[u8]) -> Self {
        Self {
            token: token.to_vec(),
            carry: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.token.is_empty() {
            return chunk.to_vec();
        }
        self.carry.extend_from_slice(chunk);
        let replaced = scrub_bytes(&self.carry, &self.token);
        let max_hold = self.token.len().saturating_sub(1);
        let hold = longest_prefix_suffix(&replaced, &self.token, max_hold);
        let emit_len = replaced.len() - hold;
        let emitted = replaced[..emit_len].to_vec();
        self.carry = replaced[emit_len..].to_vec();
        emitted
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        if self.token.is_empty() {
            return self.carry;
        }
        scrub_bytes(&self.carry, &self.token)
    }
}

fn longest_prefix_suffix(haystack: &[u8], needle: &[u8], max_len: usize) -> usize {
    let limit = max_len.min(haystack.len());
    for len in (1..=limit).rev() {
        if haystack[haystack.len() - len..] == needle[..len] {
            return len;
        }
    }
    0
}

/// Replace every occurrence of `token` in `bytes` with `[REDACTED]`.
pub(crate) fn scrub_bytes(bytes: &[u8], token: &[u8]) -> Vec<u8> {
    if token.is_empty() || bytes.len() < token.len() {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if idx + token.len() <= bytes.len() && &bytes[idx..idx + token.len()] == token {
            out.extend_from_slice(REDACTED_MARKER);
            idx += token.len();
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    out
}

/// Replace every occurrence of `token` in `text` with `[REDACTED]`.
pub(crate) fn scrub_str(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    text.replace(token, "[REDACTED]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use barge::testing::TempDir;

    fn write_token_file(dir: &Path, name: &str, contents: &str, mode: u32) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn token_file_requires_0600_owner_non_symlink_and_config_dir_containment() {
        let temp = TempDir::new("barged-token-validate").unwrap();
        let config_dir = temp.folder("config").unwrap();
        let home = temp.folder("home").unwrap();
        let euid = current_euid();

        // Valid 0600 file inside config_dir succeeds.
        let valid_path = write_token_file(&config_dir, "git-token", "ghp_valid_123\n", 0o600);
        let cfg = GitCredentialsConfig {
            token_file: valid_path.clone(),
            repositories: vec!["inflatable-cookie/praxis".to_string()],
        };
        let policy = resolve_and_validate(&cfg, Some(&config_dir), &home, euid).unwrap();
        assert_eq!(
            read_validated_token(&policy).unwrap().as_str(),
            "ghp_valid_123"
        );

        // Relative path inside config_dir also resolves cleanly.
        let rel_cfg = GitCredentialsConfig {
            token_file: PathBuf::from("git-token"),
            repositories: vec!["inflatable-cookie/praxis".to_string()],
        };
        assert!(resolve_and_validate(&rel_cfg, Some(&config_dir), &home, euid).is_ok());

        // Wrong permissions (0644, 0400, 0660) fail.
        for bad_mode in [0o644, 0o400, 0o660, 0o700] {
            let bad = write_token_file(
                &config_dir,
                &format!("bad-mode-{bad_mode:04o}"),
                "ghp_secret",
                bad_mode,
            );
            let bad_cfg = GitCredentialsConfig {
                token_file: bad,
                repositories: vec![],
            };
            let err = resolve_and_validate(&bad_cfg, Some(&config_dir), &home, euid).unwrap_err();
            assert!(
                err.message().contains("expected 0600"),
                "expected mode error for {bad_mode:04o}: {}",
                err.message()
            );
        }

        // Wrong owner UID fails.
        let owner_err =
            resolve_and_validate(&cfg, Some(&config_dir), &home, euid.wrapping_add(1)).unwrap_err();
        assert!(
            owner_err.message().contains("owned by uid"),
            "unexpected owner error: {}",
            owner_err.message()
        );

        // Outside config_dir fails.
        let outside = write_token_file(temp.path(), "outside-token", "ghp_secret", 0o600);
        let outside_cfg = GitCredentialsConfig {
            token_file: outside.clone(),
            repositories: vec![],
        };
        let outside_err =
            resolve_and_validate(&outside_cfg, Some(&config_dir), &home, euid).unwrap_err();
        assert!(
            outside_err
                .message()
                .contains("inside barged config directory"),
            "unexpected containment error: {}",
            outside_err.message()
        );

        // Symlink inside config_dir fails (even if target is 0600).
        let link_path = config_dir.join("link-token");
        std::os::unix::fs::symlink(&outside, &link_path).unwrap();
        let link_cfg = GitCredentialsConfig {
            token_file: link_path,
            repositories: vec![],
        };
        let link_err = resolve_and_validate(&link_cfg, Some(&config_dir), &home, euid).unwrap_err();
        assert!(
            link_err.message().contains("must not be a symlink"),
            "unexpected symlink error: {}",
            link_err.message()
        );

        // Empty token fails.
        let empty = write_token_file(&config_dir, "empty-token", "   \n", 0o600);
        let empty_cfg = GitCredentialsConfig {
            token_file: empty,
            repositories: vec![],
        };
        assert!(resolve_and_validate(&empty_cfg, Some(&config_dir), &home, euid).is_err());

        // SecretToken Debug never leaks the token.
        let tok = SecretToken::new("ghp_SENTINEL_DEBUG_SECRET");
        assert!(!format!("{tok:?}").contains("ghp_SENTINEL_DEBUG_SECRET"));
    }

    #[test]
    fn credential_server_answers_listed_repo_and_refuses_unlisted_with_audit_logs() {
        let temp = TempDir::new("barged-cred-server").unwrap();
        let build_root = temp.folder("build").unwrap();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let logs_sink = Arc::clone(&logs);
        let audit: AuditLogger = Arc::new(move |line| {
            logs_sink.lock().unwrap().push(line.to_string());
        });

        let sentinel = "ghp_SENTINEL_CRED_SERVER_12345";
        let server = CredentialServer::start(
            "run-audit-1".to_string(),
            SecretToken::new(sentinel),
            vec!["inflatable-cookie/praxis".to_string()],
            &build_root,
            None,
            audit,
        )
        .unwrap();

        let query = |input: &[u8]| -> String {
            let mut stream = UnixStream::connect(server.socket_path()).unwrap();
            stream.write_all(input).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let mut out = String::new();
            stream.read_to_string(&mut out).unwrap();
            out
        };

        // Listed repository (.git suffix and bare) is allowed.
        let ok_git =
            query(b"protocol=https\nhost=github.com\npath=inflatable-cookie/praxis.git\n\n");
        assert_eq!(
            ok_git,
            format!("username=x-access-token\npassword={sentinel}\n")
        );

        let ok_bare = query(b"protocol=https\nhost=github.com\npath=inflatable-cookie/praxis\n\n");
        assert_eq!(
            ok_bare,
            format!("username=x-access-token\npassword={sentinel}\n")
        );

        // Unlisted repository is refused.
        let bad_repo =
            query(b"protocol=https\nhost=github.com\npath=inflatable-cookie/other.git\n\n");
        assert_eq!(bad_repo, "quit=1\n");

        // Wrong host is refused.
        let bad_host =
            query(b"protocol=https\nhost=gitlab.com\npath=inflatable-cookie/praxis.git\n\n");
        assert_eq!(bad_host, "quit=1\n");

        // Non-HTTPS is refused.
        let bad_proto =
            query(b"protocol=http\nhost=github.com\npath=inflatable-cookie/praxis.git\n\n");
        assert_eq!(bad_proto, "quit=1\n");

        // Extra path segment is refused.
        let bad_subpath =
            query(b"protocol=https\nhost=github.com\npath=inflatable-cookie/praxis/extra\n\n");
        assert_eq!(bad_subpath, "quit=1\n");

        let recorded = logs.lock().unwrap();
        assert_eq!(recorded.len(), 6);
        assert!(recorded[0].contains("run=run-audit-1"));
        assert!(recorded[0].contains("inflatable-cookie/praxis"));
        assert!(recorded[0].contains("decision=allowed"));
        assert!(recorded[2].contains("run=run-audit-1"));
        assert!(recorded[2].contains("inflatable-cookie/other"));
        assert!(recorded[2].contains("decision=refused"));
        for line in recorded.iter() {
            assert!(
                !line.contains(sentinel),
                "token must never appear in audit logs: {line}"
            );
        }
    }

    #[test]
    fn helper_command_quotes_paths_safely() {
        let cmd = helper_command(
            Path::new("/tmp/dir with 'quote'/exec-helper"),
            Path::new("/tmp/sock dir/c.sock"),
        )
        .unwrap();
        assert_eq!(
            cmd,
            "!'/tmp/dir with '\\''quote'\\''/exec-helper' __git-credential '/tmp/sock dir/c.sock'"
        );
        assert!(helper_command(Path::new("/tmp/bad\npath"), Path::new("/tmp/s")).is_err());
    }

    #[test]
    fn token_scrubber_redacts_tokens_across_chunk_boundaries() {
        let token = b"ghp_CHUNK_SPLIT_TOKEN_42";
        let full = b"prefix ghp_CHUNK_SPLIT_TOKEN_42 middle ghp_CHUNK_SPLIT_TOKEN_42 suffix";
        for split in 1..full.len() {
            let mut scrubber = TokenScrubber::new(token);
            let mut out = scrubber.push(&full[..split]);
            out.extend_from_slice(&scrubber.push(&full[split..]));
            out.extend_from_slice(&scrubber.finish());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "prefix [REDACTED] middle [REDACTED] suffix",
                "split at {split}"
            );
        }
    }

    /// In transient mode podman sees only the shared directory, so a deep build
    /// root must fall back there and never to this daemon's temp dir or `/tmp`.
    #[test]
    fn transient_socket_fallback_stays_in_the_shared_runtime_dir() {
        let deep = PathBuf::from(format!("/{}", "build".repeat(40)));
        let shared = PathBuf::from("/run/user/1000/barged");
        let chosen = choose_cred_socket_path(&deep, Some(&shared)).expect("shared fallback");
        assert!(chosen.starts_with(&shared), "{}", chosen.display());
        assert!(chosen.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
        assert!(!chosen.starts_with("/tmp"), "{}", chosen.display());
        assert!(
            !chosen.starts_with(std::env::temp_dir()),
            "{}",
            chosen.display()
        );

        let too_long = PathBuf::from(format!("/run/user/1000/{}", "barged".repeat(20)));
        let error = choose_cred_socket_path(&deep, Some(&too_long))
            .expect_err("no temp fallback when the shared dir is too long");
        assert!(error.to_string().contains("exceeds"), "{error}");
    }

    /// Without transient units, the relay shares this namespace, so the temp
    /// fallbacks still apply.
    #[test]
    fn local_socket_fallback_keeps_the_temp_dir_chain() {
        let deep = PathBuf::from(format!("/{}", "build".repeat(40)));
        let chosen = choose_cred_socket_path(&deep, None).expect("temp fallback");
        assert!(chosen.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
    }
}
