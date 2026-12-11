//! Initiator secret configuration (`secrets.json`), policy enforcement,
//! resolution (`env`, `file`, `command`), and Git credential relay policy/fill.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{GitRelayPolicy, RunMode, RunPhase};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use crate::git_url::{declared_repo, declares, normalize_git_path};
use crate::{Error, ErrorKind, Result};

/// Default timeout when resolving a `{command: [...]}` secret source or
/// running `git credential fill`.
pub const SECRET_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SECRET_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Environment variables owned by the executor that a secret may never overwrite.
const RESERVED_SECRET_ENV_VARS: &[&str] = &[
    "BARGE_WORK_DIR",
    "BARGE_SCRATCH_DIR",
    "BARGE_CACHE_DIR",
    "BARGE_SHARED_CACHE_DIR",
    "TMPDIR",
    "TMP",
    "TEMP",
    "HOME",
    "PATH",
    "USER",
    "CARGO_TARGET_DIR",
];

/// Where the initiator obtains a named secret's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSource {
    /// Read from an environment variable on the initiator.
    Env(String),
    /// Read from a file on the initiator (supports leading `~/`).
    File(PathBuf),
    /// Run an argv directly (no shell) on the initiator and read trimmed stdout.
    Command(Vec<String>),
}

/// How `barged` presents a forwarded secret to an authorised run phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretPresentation {
    /// Set as an environment variable on that phase's process.
    Env(String),
    /// Write as a `0600` file in the phase's private runtime dir and expose its
    /// path as `BARGE_SECRET_<NAME>_FILE`.
    File(String),
    /// Serve through the phase's ephemeral Git credential helper for `host` and
    /// any matching `paths` prefix.
    Git {
        /// Allowed Git host (case-insensitive, for example `"github.com"`).
        host: String,
        /// Allowed path prefixes (for example `["inflatable-cookie/praxis"]`).
        paths: Vec<String>,
    },
}

impl SecretPresentation {
    /// Validate presentation names, hosts and path prefixes.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Env(name) => validate_secret_env_name(name),
            Self::File(name) => validate_secret_file_name(name),
            Self::Git { host, paths } => {
                validate_host(host)?;
                if paths.is_empty() {
                    return Err(Error::usage(
                        "git secret presentation requires at least one path prefix",
                    ));
                }
                for path in paths {
                    validate_git_path_prefix(path)?;
                }
                Ok(())
            }
        }
    }
}

/// One operator-configured secret entry in `secrets.json`.
///
/// A field this build does not know is ignored: the file is the operator's, a
/// client pinned to an older Barge reads it, and a newer Barge may add to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretEntry {
    /// Where to read the secret value on the initiator.
    pub source: SecretSource,
    /// Remote machines authorised to receive this secret (default deny).
    #[serde(default)]
    pub machines: Vec<String>,
    /// Phases allowed to receive this secret (`["prepare"]` by default).
    #[serde(
        default = "default_secret_phases",
        deserialize_with = "deserialize_known_phases"
    )]
    pub phases: Vec<RunPhase>,
    /// How `barged` presents this secret.
    pub present: SecretPresentation,
}

fn deserialize_known_phases<'de, D>(deserializer: D) -> std::result::Result<Vec<RunPhase>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let phases = Vec::<RunPhase>::deserialize(deserializer)?;
    if phases.contains(&RunPhase::Unknown) {
        return Err(serde::de::Error::custom("unknown phase"));
    }
    Ok(phases)
}

fn default_secret_phases() -> Vec<RunPhase> {
    vec![RunPhase::Prepare]
}

/// Account-level `secrets.json` document stored beside `run-targets.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretsConfig {
    /// Named secret definitions keyed by secret name.
    pub secrets: BTreeMap<String, SecretEntry>,
}

impl SecretsConfig {
    /// Load and validate `<state_dir>/secrets.json`. Returns an empty config
    /// (denying all requests) when the file does not exist.
    pub fn read(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join("secrets.json");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!("cannot read {}: {error}", path.display()),
                ))
            }
        };
        let config: Self = serde_json::from_slice(&bytes).map_err(|error| {
            Error::new(
                ErrorKind::UnknownState,
                format!("invalid {}: {error}", path.display()),
            )
        })?;
        config.validate(&path)?;
        Ok(config)
    }

    fn validate(&self, path: &Path) -> Result<()> {
        for (name, entry) in &self.secrets {
            validate_secret_name(name).map_err(|error| invalid_config(path, error))?;
            validate_source(&entry.source).map_err(|error| invalid_config(path, error))?;
            if entry.phases.is_empty() {
                return Err(invalid_config(
                    path,
                    format!("secret {name:?} must allow at least one phase"),
                ));
            }
            if entry.phases.contains(&RunPhase::Unknown) {
                return Err(invalid_config(
                    path,
                    format!("secret {name:?} has an unknown phase"),
                ));
            }
            entry
                .present
                .validate()
                .map_err(|error| invalid_config(path, format!("secret {name:?}: {error}")))?;
        }
        Ok(())
    }

    /// Authorise and resolve every requested secret for `machine` using
    /// `resolver`. Unknown or unauthorised names fail before any secret is read.
    pub fn resolve_for_machine(
        &self,
        machine: &str,
        names: &[String],
        resolver: &dyn SecretResolver,
    ) -> Result<Vec<ResolvedSecret>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen = BTreeSet::new();
        let mut authorised = Vec::with_capacity(names.len());
        for name in names {
            validate_secret_name(name)?;
            if !seen.insert(name.as_str()) {
                return Err(Error::usage(format!(
                    "secret {name:?} is listed more than once in the request"
                )));
            }
            let Some(entry) = self.secrets.get(name) else {
                return Err(Error::refused(format!(
                    "secret {name:?} is not configured in secrets.json"
                )));
            };
            if !entry.machines.iter().any(|allowed| allowed == machine) {
                return Err(Error::refused(format!(
                    "secret {name:?} is not authorised for machine {machine:?}"
                )));
            }
            authorised.push((name.as_str(), entry));
        }

        let mut resolved = Vec::with_capacity(authorised.len());
        for (name, entry) in authorised {
            let value = resolver.resolve(name, &entry.source)?;
            if value.is_empty() {
                return Err(Error::refused(format!(
                    "secret {name:?} resolved to an empty value"
                )));
            }
            if value.contains('\0') {
                return Err(Error::refused(format!(
                    "secret {name:?} contains a NUL byte"
                )));
            }
            resolved.push(ResolvedSecret {
                name: name.to_owned(),
                phases: entry.phases.clone(),
                present: entry.present.clone(),
                value,
            });
        }
        Ok(resolved)
    }
}

/// One resolved secret delivered inside a [`crate::SealedPayload`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedSecret {
    /// Secret name (used for redaction markers and audit logs).
    pub name: String,
    /// Phases allowed to receive this secret.
    #[serde(deserialize_with = "deserialize_known_phases")]
    pub phases: Vec<RunPhase>,
    /// How `barged` presents this secret.
    pub present: SecretPresentation,
    /// Resolved secret value, zeroized when dropped.
    #[serde(
        serialize_with = "serialize_zeroizing_string",
        deserialize_with = "deserialize_zeroizing_string"
    )]
    pub value: Zeroizing<String>,
}

impl fmt::Debug for ResolvedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedSecret")
            .field("name", &self.name)
            .field("phases", &self.phases)
            .field("present", &self.present)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// One Git credential returned by the initiator's `git credential fill` and
/// sealed to `barged`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayedGitCredential {
    /// Username from `git credential fill`.
    #[serde(
        serialize_with = "serialize_zeroizing_string",
        deserialize_with = "deserialize_zeroizing_string"
    )]
    pub username: Zeroizing<String>,
    /// Password or token from `git credential fill`.
    #[serde(
        serialize_with = "serialize_zeroizing_string",
        deserialize_with = "deserialize_zeroizing_string"
    )]
    pub password: Zeroizing<String>,
}

impl fmt::Debug for RelayedGitCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayedGitCredential")
            .field("username", &"<redacted>")
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Seam for resolving initiator secret sources (injectable in tests).
pub trait SecretResolver: Send + Sync {
    /// Resolve `source` for secret `name`, never exposing the value in errors.
    fn resolve(&self, name: &str, source: &SecretSource) -> Result<Zeroizing<String>>;
}

/// Production [`SecretResolver`] reading process env, files and commands.
#[derive(Debug, Clone, Copy)]
pub struct SystemSecretResolver {
    /// Timeout for `{command: [...]}` sources.
    pub command_timeout: Duration,
}

impl Default for SystemSecretResolver {
    fn default() -> Self {
        Self {
            command_timeout: SECRET_COMMAND_TIMEOUT,
        }
    }
}

impl SecretResolver for SystemSecretResolver {
    fn resolve(&self, name: &str, source: &SecretSource) -> Result<Zeroizing<String>> {
        match source {
            SecretSource::Env(var) => {
                let value = std::env::var(var).map_err(|_| {
                    Error::refused(format!(
                        "secret {name:?}: environment variable {var:?} is not set"
                    ))
                })?;
                Ok(Zeroizing::new(value))
            }
            SecretSource::File(path) => {
                let resolved = expand_tilde(path);
                let mut file = fs::File::open(&resolved).map_err(|error| {
                    Error::new(
                        ErrorKind::Io,
                        format!(
                            "secret {name:?}: cannot open file {}: {error}",
                            resolved.display()
                        ),
                    )
                })?;
                let mut raw = Zeroizing::new(Vec::new());
                Read::by_ref(&mut file)
                    .take((MAX_SECRET_BYTES + 1) as u64)
                    .read_to_end(&mut raw)
                    .map_err(|error| {
                        Error::new(
                            ErrorKind::Io,
                            format!(
                                "secret {name:?}: cannot read file {}: {error}",
                                resolved.display()
                            ),
                        )
                    })?;
                if raw.len() > MAX_SECRET_BYTES {
                    return Err(Error::refused(format!(
                        "secret {name:?}: file {} exceeds {MAX_SECRET_BYTES} bytes",
                        resolved.display()
                    )));
                }
                let text = String::from_utf8(raw.to_vec()).map_err(|_| {
                    Error::refused(format!(
                        "secret {name:?}: file {} is not valid UTF-8",
                        resolved.display()
                    ))
                })?;
                let trimmed = text.trim_end_matches(['\r', '\n']).to_owned();
                Ok(Zeroizing::new(trimmed))
            }
            SecretSource::Command(argv) => {
                let Some((program, args)) = argv.split_first() else {
                    return Err(Error::usage(format!(
                        "secret {name:?}: command argv must not be empty"
                    )));
                };
                let output = run_bounded_command(program, args, None, self.command_timeout)
                    .map_err(|reason| Error::refused(format!("secret {name:?}: {reason}")))?;
                let text = String::from_utf8(output.to_vec()).map_err(|_| {
                    Error::refused(format!(
                        "secret {name:?}: command output is not valid UTF-8"
                    ))
                })?;
                Ok(Zeroizing::new(text.trim().to_owned()))
            }
        }
    }
}

/// Effective initiator-side policy for the on-demand Git credential relay on one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGitRelay {
    /// Allowed phases (empty means relay is disabled).
    pub phases: Vec<RunPhase>,
    /// Allowed hosts (lowercased).
    pub hosts: Vec<String>,
    /// Repositories the run declared, as `host/path`. A path ending in `/`
    /// covers every repository below it.
    pub repos: Vec<String>,
}

impl EffectiveGitRelay {
    /// Compute the effective relay policy for a target machine, its reported
    /// run mode, and the request's source repository URL.
    pub fn resolve(
        configured: Option<&GitRelayPolicy>,
        mode: Option<RunMode>,
        source_repo: &str,
    ) -> Self {
        let default_hosts = || default_relay_hosts(source_repo);
        let source = || declared_repo(source_repo).into_iter().collect::<Vec<_>>();
        let disabled = || Self {
            phases: Vec::new(),
            hosts: Vec::new(),
            repos: Vec::new(),
        };
        match configured {
            Some(GitRelayPolicy::Disabled) => disabled(),
            Some(GitRelayPolicy::Configured {
                hosts,
                phases,
                repos,
            }) => {
                let hosts = hosts
                    .as_ref()
                    .map(|list| {
                        list.iter()
                            .map(|host| host.to_ascii_lowercase())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_else(default_hosts);
                let phases = phases.clone().unwrap_or_else(|| vec![RunPhase::Prepare]);
                let mut declared = source();
                declared.extend(repos.iter().cloned());
                Self {
                    phases,
                    hosts,
                    repos: declared,
                }
            }
            None => match mode {
                // Default on for managed machines in prepare; off by default on workstations.
                Some(RunMode::Managed) => Self {
                    phases: vec![RunPhase::Prepare],
                    hosts: default_hosts(),
                    repos: source(),
                },
                Some(RunMode::Workstation) | Some(RunMode::Unknown) | None => disabled(),
            },
        }
    }

    /// True when the relay is active for at least one phase.
    pub fn is_enabled(&self) -> bool {
        !self.phases.is_empty() && !self.hosts.is_empty()
    }

    /// Add a repository the run's source names, such as a submodule.
    pub(crate) fn declare(&mut self, url: &str) {
        self.repos.extend(declared_repo(url));
    }

    /// Check whether a Git credential request is allowed: an allowed phase,
    /// `https`, an allowed host and a repository the run declared.
    pub fn check(
        &self,
        phase: RunPhase,
        protocol: &str,
        host: &str,
        path: Option<&str>,
    ) -> std::result::Result<(), &'static str> {
        if !self.phases.contains(&phase) {
            return Err("phase is not allowed by git_relay policy");
        }
        if !protocol.eq_ignore_ascii_case("https") {
            return Err("only https protocol is allowed by git_relay");
        }
        if host.is_empty()
            || !self
                .hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(host))
        {
            return Err("host is not allowed by git_relay policy");
        }
        if !path
            .and_then(normalize_git_path)
            .is_some_and(|path| declares(&self.repos, host, &path))
        {
            return Err("repository is not declared by this run");
        }
        Ok(())
    }
}

/// Extract the default allowed Git relay hosts from `source_repo`: the source
/// repository's host (when it is a URL or SCP-style Git address) plus `github.com`.
pub fn default_relay_hosts(source_repo: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    if let Some(host) = extract_repo_host(source_repo) {
        let lower = host.to_ascii_lowercase();
        if !lower.is_empty() && !hosts.contains(&lower) {
            hosts.push(lower);
        }
    }
    if !hosts.iter().any(|h| h == "github.com") {
        hosts.push("github.com".to_owned());
    }
    hosts
}

/// Extract the host portion from an `https://`, `http://`, `ssh://`, `git://`
/// or SCP-style `git@host:owner/repo` repository URL.
pub fn extract_repo_host(repo: &str) -> Option<String> {
    let trimmed = repo.trim();
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split('/').next()?;
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = strip_port(host_port);
        return (!host.is_empty()).then(|| host.to_owned());
    }
    if let Some((user_host, path)) = trimmed.split_once(':') {
        if !path.is_empty() && !user_host.contains('/') {
            let host = user_host.rsplit_once('@').map_or(user_host, |(_, h)| h);
            return (!host.is_empty()).then(|| host.to_owned());
        }
    }
    None
}

fn strip_port(host_port: &str) -> &str {
    if host_port.starts_with('[') {
        host_port
            .split_once(']')
            .map_or(host_port, |(bracketed, _)| &bracketed[1..])
    } else {
        host_port.split_once(':').map_or(host_port, |(h, _)| h)
    }
}

/// Seam for running `git credential fill` on the initiator (injectable in tests).
pub trait GitCredentialFiller: Send + Sync {
    /// Fill credentials for `(protocol, host, path)`. Returns `Ok(None)` when
    /// no credential is available.
    fn fill(
        &self,
        protocol: &str,
        host: &str,
        path: Option<&str>,
    ) -> Result<Option<RelayedGitCredential>>;
}

/// Production [`GitCredentialFiller`] invoking the initiator's own `git credential fill`.
#[derive(Debug, Clone, Copy)]
pub struct SystemGitCredentialFiller {
    /// Timeout for `git credential fill`.
    pub timeout: Duration,
}

impl Default for SystemGitCredentialFiller {
    fn default() -> Self {
        Self {
            timeout: SECRET_COMMAND_TIMEOUT,
        }
    }
}

impl GitCredentialFiller for SystemGitCredentialFiller {
    fn fill(
        &self,
        protocol: &str,
        host: &str,
        path: Option<&str>,
    ) -> Result<Option<RelayedGitCredential>> {
        let has_control = |s: &str| s.contains(['\n', '\r', '\0']);
        if protocol.is_empty()
            || host.is_empty()
            || has_control(protocol)
            || has_control(host)
            || path.is_some_and(has_control)
        {
            return Ok(None);
        }
        let mut stdin = format!("protocol={protocol}\nhost={host}\n");
        if let Some(path) = path.filter(|p| !p.is_empty()) {
            stdin.push_str(&format!("path={path}\n"));
        }
        stdin.push('\n');
        let args = ["credential".to_owned(), "fill".to_owned()];
        let stdout = match run_bounded_command("git", &args, Some(stdin.as_bytes()), self.timeout) {
            Ok(bytes) => bytes,
            Err(_) => return Ok(None),
        };
        Ok(parse_git_credential_fill(&stdout))
    }
}

/// Parse `username=` and `password=` lines from `git credential fill` output.
pub fn parse_git_credential_fill(bytes: &[u8]) -> Option<RelayedGitCredential> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut username = None;
    let mut password = None;
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            break;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "username" => username = Some(Zeroizing::new(value.to_owned())),
            "password" => password = Some(Zeroizing::new(value.to_owned())),
            _ => {}
        }
    }
    let username = username.filter(|v| !v.is_empty())?;
    let password = password.filter(|v| !v.is_empty())?;
    Some(RelayedGitCredential { username, password })
}

fn kill_child_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            if pid > 0 {
                // SAFETY: `child` was spawned with `process_group(0)` and has
                // not yet been reaped, so `-pid` targets only its process group.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
        }
    }
    let _ = child.kill();
}

fn run_bounded_command(
    program: &str,
    args: &[String],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> std::result::Result<Zeroizing<Vec<u8>>, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("cannot run {program:?}: {error}"))?;

    if let Some(input) = stdin_data {
        if let Some(mut child_stdin) = child.stdin.take() {
            let _ = child_stdin.write_all(input);
        }
    }

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| format!("cannot capture stdout of {program:?}"))?;
    let reader = thread::spawn(move || {
        let mut buf = Zeroizing::new(Vec::new());
        let mut limited = stdout_pipe.take((MAX_SECRET_BYTES + 1) as u64);
        let res = limited.read_to_end(&mut buf);
        res.map(|_| buf)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_child_group(&mut child);
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(format!(
                        "command {program:?} timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => {
                kill_child_group(&mut child);
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("cannot wait for {program:?}: {error}"));
            }
        }
    };

    let output = reader
        .join()
        .map_err(|_| format!("stdout reader for {program:?} panicked"))?
        .map_err(|error| format!("cannot read stdout of {program:?}: {error}"))?;

    if !status.success() {
        return Err(format!("command {program:?} exited with status {status}"));
    }
    if output.len() > MAX_SECRET_BYTES {
        return Err(format!(
            "command {program:?} output exceeded {MAX_SECRET_BYTES} bytes"
        ));
    }
    Ok(output)
}

fn validate_secret_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::usage(format!(
            "secret name {name:?} must be 1..=64 ASCII letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

fn validate_source(source: &SecretSource) -> Result<()> {
    match source {
        SecretSource::Env(name) => {
            if name.is_empty() || name.contains('=') || name.contains('\0') {
                return Err(Error::usage(format!(
                    "secret env source {name:?} must be a valid variable name"
                )));
            }
            Ok(())
        }
        SecretSource::File(path) => {
            let text = path.to_string_lossy();
            if text.trim().is_empty() || text.contains('\0') {
                return Err(Error::usage("secret file source path must not be empty"));
            }
            Ok(())
        }
        SecretSource::Command(argv) => {
            if argv.first().is_none_or(|arg| arg.trim().is_empty()) {
                return Err(Error::usage("secret command source argv must not be empty"));
            }
            Ok(())
        }
    }
}

/// Validate an environment variable target for a secret presentation.
pub fn validate_secret_env_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('=') || name.contains('\0') {
        return Err(Error::usage(format!(
            "invalid secret env variable name {name:?}"
        )));
    }
    if RESERVED_SECRET_ENV_VARS.contains(&name) {
        return Err(Error::usage(format!(
            "secret env variable {name:?} is reserved by barged"
        )));
    }
    Ok(())
}

/// Validate a file secret name, which becomes `BARGE_SECRET_<NAME>_FILE`.
pub fn validate_secret_file_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || name.as_bytes()[0].is_ascii_digit()
    {
        return Err(Error::usage(format!(
            "secret file name {name:?} must be 1..=64 ASCII letters, digits or '_' (not starting with a digit)"
        )));
    }
    Ok(())
}

/// Validate a bare hostname (optionally with `:port`) for Git relay or secret rules.
pub fn validate_host(host: &str) -> Result<()> {
    if host.is_empty()
        || host.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || host.contains("://")
        || host.contains('/')
        || host.contains('@')
    {
        return Err(Error::usage(format!(
            "git secret host {host:?} must be a bare hostname"
        )));
    }
    Ok(())
}

fn validate_git_path_prefix(path: &str) -> Result<()> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || trimmed.contains("..")
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
    {
        return Err(Error::usage(format!(
            "git secret path prefix {path:?} is invalid"
        )));
    }
    Ok(())
}

fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        std::env::var_os("HOME")
            .map_or_else(|| path.to_path_buf(), |home| PathBuf::from(home).join(rest))
    } else {
        path.to_path_buf()
    }
}

fn invalid_config(path: &Path, error: impl fmt::Display) -> Error {
    Error::new(
        ErrorKind::UnknownState,
        format!("invalid {}: {error}", path.display()),
    )
}

fn serialize_zeroizing_string<S: Serializer>(
    value: &Zeroizing<String>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(value.as_str())
}

fn deserialize_zeroizing_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Zeroizing<String>, D::Error> {
    String::deserialize(deserializer).map(Zeroizing::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge::testing::TempDir;

    struct FakeResolver(BTreeMap<String, String>);

    impl SecretResolver for FakeResolver {
        fn resolve(&self, name: &str, _source: &SecretSource) -> Result<Zeroizing<String>> {
            self.0
                .get(name)
                .map(|v| Zeroizing::new(v.clone()))
                .ok_or_else(|| Error::refused(format!("missing fake secret {name}")))
        }
    }

    #[test]
    fn policy_is_default_deny_and_scopes_machines_and_phases() {
        let temp = TempDir::new("barge-secrets-policy").unwrap();
        let empty = SecretsConfig::read(temp.path()).unwrap();
        let resolver = FakeResolver(BTreeMap::from([("tok".into(), "sentinel-val".into())]));
        let err = empty
            .resolve_for_machine("bazzite", &["tok".into()], &resolver)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Refused);

        fs::write(
            temp.child("secrets.json"),
            r#"{
                "secrets": {
                    "tok": {
                        "source": { "env": "TOK" },
                        "machines": ["bazzite"],
                        "present": { "env": "API_TOKEN" }
                    }
                }
            }"#,
        )
        .unwrap();
        let config = SecretsConfig::read(temp.path()).unwrap();
        // Wrong machine is refused.
        let err = config
            .resolve_for_machine("other-box", &["tok".into()], &resolver)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Refused);
        assert!(!err.message().contains("sentinel-val"));

        // Authorised machine resolves with prepare-only default phase.
        let resolved = config
            .resolve_for_machine("bazzite", &["tok".into()], &resolver)
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].phases, vec![RunPhase::Prepare]);
        assert_eq!(resolved[0].value.as_str(), "sentinel-val");
        assert!(!format!("{:?}", resolved[0]).contains("sentinel-val"));
    }

    /// `secrets.json` is the operator's to write and every Barge version reads
    /// it, so a field a newer writer adds must not stop this one.
    #[test]
    fn unknown_fields_in_secrets_json_are_ignored_and_the_secret_resolves() {
        let temp = TempDir::new("barge-secrets-compat").unwrap();
        fs::write(
            temp.child("secrets.json"),
            r#"{
                "future_document": { "written_by": "barge/9" },
                "secrets": {
                    "tok": {
                        "source": { "env": "TOK" },
                        "machines": ["bazzite"],
                        "present": { "env": "API_TOKEN" },
                        "future_entry": { "rotation": "weekly" }
                    }
                }
            }"#,
        )
        .unwrap();

        let config = SecretsConfig::read(temp.path()).expect("a newer secrets.json still reads");
        let resolver = FakeResolver(BTreeMap::from([("tok".into(), "sentinel-val".into())]));
        let resolved = config
            .resolve_for_machine("bazzite", &["tok".into()], &resolver)
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "tok");
        assert_eq!(resolved[0].value.as_str(), "sentinel-val");
    }

    #[test]
    fn system_resolver_handles_file_and_command_sources_and_timeout() {
        let temp = TempDir::new("barge-secrets-sources").unwrap();
        let file = temp.child("token.txt");
        fs::write(&file, "file-secret-value\n").unwrap();

        let resolver = SystemSecretResolver {
            command_timeout: Duration::from_millis(300),
        };
        let from_file = resolver.resolve("f", &SecretSource::File(file)).unwrap();
        assert_eq!(from_file.as_str(), "file-secret-value");

        // `env` source reads an existing process variable and refuses unset ones.
        let from_env = resolver
            .resolve("e", &SecretSource::Env("PATH".into()))
            .unwrap();
        assert!(!from_env.is_empty());
        let missing_env = resolver
            .resolve(
                "missing",
                &SecretSource::Env("BARGE_DEFINITELY_UNSET_SECRET_VAR_999".into()),
            )
            .unwrap_err();
        assert_eq!(missing_env.kind(), ErrorKind::Refused);

        let from_cmd = resolver
            .resolve(
                "c",
                &SecretSource::Command(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf '  cmd-secret-value \\n'".into(),
                ]),
            )
            .unwrap();
        assert_eq!(from_cmd.as_str(), "cmd-secret-value");

        let timed_out = resolver
            .resolve(
                "slow",
                &SecretSource::Command(vec!["/bin/sleep".into(), "5".into()]),
            )
            .unwrap_err();
        assert_eq!(timed_out.kind(), ErrorKind::Refused);
        assert!(timed_out.message().contains("timed out"));
    }

    #[test]
    fn default_git_relay_policy_handles_managed_vs_workstation_and_hosts() {
        let managed = EffectiveGitRelay::resolve(
            None,
            Some(RunMode::Managed),
            "ssh://git@git.example.com/team/repo.git",
        );
        assert_eq!(managed.phases, vec![RunPhase::Prepare]);
        assert_eq!(managed.hosts, vec!["git.example.com", "github.com"]);
        let source = Some("team/repo.git");
        let check = |phase, host, path| managed.check(phase, "https", host, path);
        assert!(check(RunPhase::Prepare, "git.example.com", source).is_ok());
        assert!(check(RunPhase::Prepare, "evil.example", source).is_err());
        assert!(check(RunPhase::Command, "git.example.com", source).is_err());
        // An allowed host is not enough: the run did not declare these.
        for path in [Some("team/other.git"), Some(""), None] {
            assert_eq!(
                check(RunPhase::Prepare, "git.example.com", path),
                Err("repository is not declared by this run"),
                "{path:?}"
            );
        }
        assert!(check(RunPhase::Prepare, "github.com", source).is_err());

        let workstation = EffectiveGitRelay::resolve(
            None,
            Some(RunMode::Workstation),
            "https://github.com/org/repo.git",
        );
        assert!(!workstation.is_enabled());

        let disabled = EffectiveGitRelay::resolve(
            Some(&GitRelayPolicy::Disabled),
            Some(RunMode::Managed),
            "https://github.com/org/repo.git",
        );
        assert!(!disabled.is_enabled());

        let custom = EffectiveGitRelay::resolve(
            Some(&GitRelayPolicy::Configured {
                hosts: Some(vec!["gitlab.internal".into()]),
                phases: Some(vec![RunPhase::Prepare, RunPhase::Command]),
                repos: vec!["gitlab.internal/libs/".into()],
            }),
            Some(RunMode::Workstation),
            "https://github.com/org/repo.git",
        );
        let listed = Some("libs/one.git");
        assert!(custom
            .check(RunPhase::Command, "https", "gitlab.internal", listed)
            .is_ok());
        // Listing a repository does not allow its host, nor drop the source.
        assert!(custom
            .check(RunPhase::Prepare, "https", "github.com", Some("org/repo"))
            .is_err());
        assert_eq!(
            custom.repos,
            ["github.com/org/repo.git", "gitlab.internal/libs/"]
        );
    }
}
