//! Health and readiness probes for a service a caller has started.
//!
//! The caller parses its own manifest into typed specs: a TCP address, an
//! HTTP endpoint with the statuses it accepts, or a command run on the local
//! host. This module executes one attempt at a time and reports what it
//! observed. Every attempt finishes within its own timeout. Host names resolve
//! on a helper thread per distinct pending lookup, so one stalled host never
//! blocks another, and concurrent attempts for one host share one lookup. At
//! most a fixed number of lookups are pending at once. IP literals never reach
//! the resolver. Command output is discarded without being captured, and HTTP
//! bodies are never read.
//!
//! A system lookup that stalls cannot be cancelled, so its thread lives until
//! the resolver returns. The pending cap bounds how many such threads can
//! exist; while the cap is full, a new host reports `ResolverBusy`.

pub mod readiness;

pub use readiness::{
    wait_until_ready, ReadinessBudget, ReadinessConfig, ReadinessOutcome, ReadinessProgress,
};

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitStatus;
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::transport::{LocalTransport, TransportSpec};
use crate::{Environment, Error};

/// The most bytes read while looking for the end of the HTTP status line. A
/// peer that streams past this without a line break is not answering.
const STATUS_LINE_LIMIT: usize = 512;

/// Resolves a host and port to socket addresses. The system resolver is the
/// only one a caller gets; tests substitute one that stalls.
pub(crate) type Resolver = fn(&str, u16) -> io::Result<Vec<SocketAddr>>;

mod sealed {
    pub trait Sealed {}
}

/// A transport that can run a probe command, end it at its deadline, and report
/// only its exit status.
///
/// Only the local host implements it. Its client process group ends at the
/// deadline and holds the command's whole lifetime, so a timed-out probe leaves
/// nothing running. A transport that starts guest processes, such as a Colima
/// VM or container, cannot make that promise through the process transport
/// alone, so it is not accepted here until it can.
pub trait CommandProbeTransport: sealed::Sealed {
    /// Run `request` to completion or its deadline and return the exit status.
    /// Output is not captured.
    fn command_status(&self, request: &TransportSpec) -> Result<ExitStatus, Error>;
}

impl sealed::Sealed for LocalTransport {}

impl CommandProbeTransport for LocalTransport {
    fn command_status(&self, request: &TransportSpec) -> Result<ExitStatus, Error> {
        self.prepare(request)?.status()
    }
}

/// What one probe checks.
#[derive(Clone, PartialEq, Eq)]
pub enum ProbeKind {
    /// A TCP connection to `host:port` succeeds.
    Tcp {
        /// Host name or IP address.
        host: String,
        /// Port to connect to.
        port: u16,
    },
    /// A `GET` over HTTP/1.1 to `host:port` answers an accepted status.
    Http {
        /// Host name or IP address. Also sent as the `Host` header.
        host: String,
        /// Port to connect to.
        port: u16,
        /// Request target, starting with `/`. Diagnostics show the path without
        /// its query, and `Debug` redacts the whole path.
        path: String,
        /// Statuses that count as ready.
        status: HttpStatus,
    },
    /// A command run on the local host exits with status zero. Its output is
    /// discarded.
    Exec {
        /// Program and arguments. Keep secrets out of these; use `env`.
        argv: Vec<OsString>,
        /// Environment overrides for the command. Values are never shown.
        env: Environment,
    },
}

impl fmt::Debug for ProbeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp { host, port } => f
                .debug_struct("Tcp")
                .field("host", host)
                .field("port", port)
                .finish(),
            Self::Http {
                host, port, status, ..
            } => f
                .debug_struct("Http")
                .field("host", host)
                .field("port", port)
                .field("path", &"<redacted>")
                .field("status", status)
                .finish(),
            Self::Exec { argv, env } => f
                .debug_struct("Exec")
                .field(
                    "program",
                    &argv.first().map(|program| program.to_string_lossy()),
                )
                .field("arguments", &argv.len().saturating_sub(1))
                .field("env", env)
                .finish(),
        }
    }
}

/// Which HTTP statuses a probe accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpStatus {
    /// Any 2xx or 3xx status, the class a health check is normally expected to
    /// answer.
    Success,
    /// Exactly this status, such as 204 or 404 for an endpoint that answers it
    /// on purpose.
    Exact(u16),
}

/// One probe of a service and the longest one attempt may take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthProbe {
    /// What the probe checks.
    pub kind: ProbeKind,
    /// The per-attempt deadline. Must be longer than zero.
    pub timeout: Duration,
    /// A caller-chosen name for diagnostics. Set it only to text the caller has
    /// decided is safe to show; [`describe`](Self::describe) shows it instead of
    /// the generated description.
    pub label: Option<String>,
}

impl HealthProbe {
    /// Build a probe with its per-attempt timeout.
    pub fn new(kind: ProbeKind, timeout: Duration) -> Self {
        Self {
            kind,
            timeout,
            label: None,
        }
    }

    /// Show `label` in diagnostics instead of the generated description.
    pub fn labelled(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// A short label for diagnostics. It shows the address of a TCP or HTTP
    /// probe, and the program name of a command. An HTTP request target is
    /// shown as `/<redacted>`, because a caller can put a credential in any
    /// path segment; set a [`labelled`](Self::labelled) name to show more. It
    /// never shows arguments, environment values or output.
    pub fn describe(&self) -> String {
        if let Some(label) = &self.label {
            return label.clone();
        }
        match &self.kind {
            ProbeKind::Tcp { host, port } => format!("tcp://{}", authority(host, *port)),
            ProbeKind::Http { host, port, .. } => {
                format!("http://{}/<redacted>", authority(host, *port))
            }
            ProbeKind::Exec { argv, .. } => match argv.first() {
                Some(program) => format!("command `{}`", program.to_string_lossy()),
                None => "command (none)".to_owned(),
            },
        }
    }
}

/// What one attempt found.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeOutcome {
    /// The probe passed.
    Ready,
    /// The service answered a complete HTTP status line outside the accepted
    /// statuses. A definite answer ends a readiness wait, because waiting
    /// does not change it.
    StatusMismatch(u16),
    /// The probe did not pass. A later attempt may.
    NotReady(ProbeFailure),
}

/// Why an attempt did not pass.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeFailure {
    /// No connection was made: the host did not resolve, or the connection
    /// was refused or reset.
    Unreachable,
    /// The attempt ran past its timeout.
    TimedOut,
    /// Too many host-name lookups are still outstanding, so this attempt did
    /// not start one. The attempt returned at once.
    ResolverBusy,
    /// The peer sent no complete HTTP status line before it closed, or sent
    /// something that is not one.
    NoStatusLine,
    /// The command exited unsuccessfully. `None` when a signal ended it.
    CommandFailed {
        /// The exit code, if the command exited rather than being signalled.
        code: Option<i32>,
    },
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable => f.write_str("no connection could be made"),
            Self::TimedOut => f.write_str("the attempt ran past its timeout"),
            Self::ResolverBusy => f.write_str("too many name lookups are still outstanding"),
            Self::NoStatusLine => f.write_str("the peer sent no complete HTTP status line"),
            Self::CommandFailed { code: Some(code) } => {
                write!(f, "the command exited with status {code}")
            }
            Self::CommandFailed { code: None } => f.write_str("the command was ended by a signal"),
        }
    }
}

/// A probe could not be run at all. A failed attempt is a [`ProbeOutcome`],
/// not this error.
#[derive(Debug)]
#[non_exhaustive]
pub enum HealthError {
    /// The probe spec is malformed. No attempt was made.
    InvalidSpec(&'static str),
    /// The local host could not start a command probe.
    Command(Error),
}

impl fmt::Display for HealthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpec(reason) => f.write_str(reason),
            Self::Command(error) => write!(f, "the health command could not run: {error}"),
        }
    }
}

impl std::error::Error for HealthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Command(error) => Some(error),
            Self::InvalidSpec(_) => None,
        }
    }
}

/// Run one attempt of `probe`, bounded by its timeout.
///
/// Command probes run on the local host through `transport`. TCP and HTTP
/// probes use the network directly and ignore it, so a caller with no command
/// probes can pass [`LocalTransport`].
pub fn run_probe<T: CommandProbeTransport + ?Sized>(
    probe: &HealthProbe,
    transport: &T,
) -> Result<ProbeOutcome, HealthError> {
    validate(probe)?;
    run_attempt(&probe.kind, probe.timeout, transport, system_resolve)
}

/// One attempt with an already-validated kind and an explicit timeout. The
/// readiness loop uses this to cut the timeout to the time left.
pub(crate) fn run_attempt<T: CommandProbeTransport + ?Sized>(
    kind: &ProbeKind,
    timeout: Duration,
    transport: &T,
    resolver: Resolver,
) -> Result<ProbeOutcome, HealthError> {
    match kind {
        ProbeKind::Tcp { host, port } => Ok(probe_tcp(resolver, host, *port, timeout)),
        ProbeKind::Http {
            host,
            port,
            path,
            status,
        } => Ok(probe_http(resolver, host, *port, path, *status, timeout)),
        ProbeKind::Exec { argv, env } => probe_exec(transport, argv, env, timeout),
    }
}

/// Check a spec before any attempt, so a malformed probe fails at once rather
/// than on its first attempt.
pub(crate) fn validate(probe: &HealthProbe) -> Result<(), HealthError> {
    if probe.timeout.is_zero() {
        return Err(HealthError::InvalidSpec(
            "probe timeout must be longer than zero",
        ));
    }
    match &probe.kind {
        ProbeKind::Tcp { host, .. } => validate_host(host),
        ProbeKind::Http {
            host, path, status, ..
        } => {
            validate_host(host)?;
            if !path.starts_with('/') || path.bytes().any(is_space_or_control) {
                return Err(HealthError::InvalidSpec(
                    "probe path must start with `/` and contain no whitespace or control characters",
                ));
            }
            if let HttpStatus::Exact(code) = status {
                if !(100..=599).contains(code) {
                    return Err(HealthError::InvalidSpec(
                        "expected HTTP status must be 100 to 599",
                    ));
                }
            }
            Ok(())
        }
        ProbeKind::Exec { argv, .. } => {
            if argv.is_empty() {
                return Err(HealthError::InvalidSpec("command probe needs a program"));
            }
            Ok(())
        }
    }
}

fn validate_host(host: &str) -> Result<(), HealthError> {
    if host.is_empty()
        || host
            .bytes()
            .any(|byte| is_space_or_control(byte) || byte == b'/')
    {
        return Err(HealthError::InvalidSpec(
            "probe host must be a name or address with no whitespace or `/`",
        ));
    }
    Ok(())
}

fn is_space_or_control(byte: u8) -> bool {
    byte <= b' ' || byte == 0x7f
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn host_header(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// The system resolver, used by every public probe.
fn system_resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((host, port).to_socket_addrs()?.collect())
}

fn probe_tcp(resolver: Resolver, host: &str, port: u16, timeout: Duration) -> ProbeOutcome {
    let deadline = Instant::now() + timeout;
    match connect(resolver, host, port, deadline) {
        Ok(_) => ProbeOutcome::Ready,
        Err(failure) => ProbeOutcome::NotReady(failure),
    }
}

fn probe_http(
    resolver: Resolver,
    host: &str,
    port: u16,
    path: &str,
    expect: HttpStatus,
    timeout: Duration,
) -> ProbeOutcome {
    let deadline = Instant::now() + timeout;
    let mut stream = match connect(resolver, host, port, deadline) {
        Ok(stream) => stream,
        Err(failure) => return ProbeOutcome::NotReady(failure),
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        host_header(host)
    );
    if let Err(error) = write_request(&mut stream, request.as_bytes(), deadline) {
        return ProbeOutcome::NotReady(failure_from(&error));
    }
    let line = match read_status_line(&mut stream, deadline) {
        Ok(line) => line,
        Err(failure) => return ProbeOutcome::NotReady(failure),
    };
    match http_status(&line) {
        Some(status) if accepts(expect, status) => ProbeOutcome::Ready,
        Some(status) => ProbeOutcome::StatusMismatch(status),
        None => ProbeOutcome::NotReady(ProbeFailure::NoStatusLine),
    }
}

fn accepts(expect: HttpStatus, status: u16) -> bool {
    match expect {
        HttpStatus::Success => (200..400).contains(&status),
        HttpStatus::Exact(code) => code == status,
    }
}

fn probe_exec<T: CommandProbeTransport + ?Sized>(
    transport: &T,
    argv: &[OsString],
    env: &Environment,
    timeout: Duration,
) -> Result<ProbeOutcome, HealthError> {
    let mut request = TransportSpec::new(argv.to_vec(), timeout, "health command probe");
    request.env = env.clone();
    match transport.command_status(&request) {
        Ok(status) if status.success() => Ok(ProbeOutcome::Ready),
        Ok(status) => Ok(ProbeOutcome::NotReady(ProbeFailure::CommandFailed {
            code: status.code(),
        })),
        Err(Error::Deadline(_)) => Ok(ProbeOutcome::NotReady(ProbeFailure::TimedOut)),
        Err(error) => Err(HealthError::Command(error)),
    }
}

/// The most host-name lookups that may be pending at once. A system lookup that
/// has stalled holds its thread, so this bounds how many threads a stalled
/// resolver can hold.
const MAX_PENDING_LOOKUPS: usize = 16;

/// Identifies one pending lookup: the name, the port and the resolver. The
/// resolver is part of the key so two resolvers never share an answer.
type LookupKey = (String, u16, usize);

/// One host-name lookup, shared by every attempt waiting on it. The first
/// attempt starts it; later attempts for the same key wait for its answer.
#[derive(Default)]
struct Lookup {
    answer: Mutex<Option<Result<Vec<SocketAddr>, ProbeFailure>>>,
    ready: Condvar,
}

impl Lookup {
    fn publish(&self, result: Result<Vec<SocketAddr>, ProbeFailure>) {
        let mut answer = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        *answer = Some(result);
        self.ready.notify_all();
    }

    /// Wait for the answer, or for `timeout` to pass. `None` means the timeout
    /// ended first.
    fn wait(&self, deadline: Instant) -> Option<Result<Vec<SocketAddr>, ProbeFailure>> {
        let mut answer = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(result) = answer.as_ref() {
                return Some(result.clone());
            }
            let left = remaining(deadline)?;
            let (guard, _) = self
                .ready
                .wait_timeout(answer, left)
                .unwrap_or_else(PoisonError::into_inner);
            answer = guard;
        }
    }
}

/// Every pending lookup, keyed by what it resolves.
static LOOKUPS: LazyLock<Mutex<HashMap<LookupKey, Arc<Lookup>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Resolve `host` within the attempt's deadline. An IP literal is never looked
/// up. Otherwise the attempt joins a pending lookup for the same name, or
/// starts one on its own thread if none is pending. It waits no longer than its
/// own deadline, so a stalled lookup ends only the attempts waiting on it.
fn resolve(
    resolver: Resolver,
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<Vec<SocketAddr>, ProbeFailure> {
    if let Ok(address) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(address, port)]);
    }
    remaining(deadline).ok_or(ProbeFailure::TimedOut)?;
    let key: LookupKey = (host.to_owned(), port, resolver as usize);
    let lookup = {
        let mut pending = LOOKUPS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = pending.get(&key) {
            Arc::clone(existing)
        } else {
            if pending.len() >= MAX_PENDING_LOOKUPS {
                return Err(ProbeFailure::ResolverBusy);
            }
            let lookup = Arc::new(Lookup::default());
            pending.insert(key.clone(), Arc::clone(&lookup));
            let thread_lookup = Arc::clone(&lookup);
            let thread_key = key.clone();
            let host = host.to_owned();
            let started = thread::Builder::new()
                .name("barge-health-resolve".to_owned())
                .spawn(move || {
                    let result = match catch_unwind(AssertUnwindSafe(|| resolver(&host, port))) {
                        Ok(Ok(addresses)) => Ok(addresses),
                        Ok(Err(_)) | Err(_) => Err(ProbeFailure::Unreachable),
                    };
                    // Remove the entry before publishing, so a later attempt
                    // starts a fresh lookup instead of reading this one.
                    LOOKUPS
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&thread_key);
                    thread_lookup.publish(result);
                });
            if started.is_err() {
                pending.remove(&key);
                return Err(ProbeFailure::Unreachable);
            }
            lookup
        }
    };
    lookup.wait(deadline).unwrap_or(Err(ProbeFailure::TimedOut))
}

/// The number of host-name lookups still pending. Tests use it to confirm a
/// resolver is idle before the next test starts.
#[cfg(test)]
pub(crate) fn pending_lookups() -> usize {
    LOOKUPS.lock().unwrap_or_else(PoisonError::into_inner).len()
}

/// Connect to the first reachable address, sharing one deadline across
/// resolution and every connection attempt. The returned stream has no
/// timeouts set.
fn connect(
    resolver: Resolver,
    host: &str,
    port: u16,
    deadline: Instant,
) -> Result<TcpStream, ProbeFailure> {
    let addresses = resolve(resolver, host, port, deadline)?;
    let mut failure = ProbeFailure::Unreachable;
    for address in addresses {
        let remaining = remaining(deadline).ok_or(ProbeFailure::TimedOut)?;
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) if is_timeout(&error) => {
                failure = ProbeFailure::TimedOut;
            }
            Err(_) => {}
        }
    }
    Err(failure)
}

fn write_request(stream: &mut TcpStream, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    let remaining = remaining(deadline).ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
    stream.set_write_timeout(Some(remaining))?;
    stream.write_all(bytes)
}

/// Read until the first line break, the deadline, or the status-line limit.
/// A response may arrive in any number of writes.
fn read_status_line(stream: &mut TcpStream, deadline: Instant) -> Result<Vec<u8>, ProbeFailure> {
    let mut line = Vec::with_capacity(64);
    let mut chunk = [0u8; 128];
    while !line.contains(&b'\n') {
        let remaining = remaining(deadline).ok_or(ProbeFailure::TimedOut)?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| ProbeFailure::Unreachable)?;
        match stream.read(&mut chunk) {
            Ok(0) => return Err(ProbeFailure::NoStatusLine),
            Ok(count) => {
                line.extend_from_slice(&chunk[..count]);
                if line.len() > STATUS_LINE_LIMIT {
                    return Err(ProbeFailure::NoStatusLine);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if is_timeout(&error) => {
                return Err(ProbeFailure::TimedOut);
            }
            Err(_) => return Err(ProbeFailure::NoStatusLine),
        }
    }
    let end = line
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(ProbeFailure::NoStatusLine)?;
    line.truncate(end + 1);
    Ok(line)
}

/// The status code of a complete HTTP/1.x status line, or `None` when no
/// definite status line arrived.
///
/// `HTTP/1.<digit> <3-digit code> <reason>` with the reason field present even
/// when empty, per RFC 9112 section 4: a line without its terminator, its
/// status code, or the space after it is a partial response, not an answer.
fn http_status(line: &[u8]) -> Option<u16> {
    let text = line.strip_suffix(b"\n")?;
    let text = text.strip_suffix(b"\r").unwrap_or(text);
    let mut parts = text.splitn(3, |byte| *byte == b' ');
    let version = parts.next()?;
    if version.len() != 8 || !version.starts_with(b"HTTP/1.") || !version[7].is_ascii_digit() {
        return None;
    }
    let status = parts.next()?;
    if status.len() != 3 || !status.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let reason = parts.next()?;
    let reason_is_valid = reason
        .iter()
        .all(|&byte| byte == b'\t' || (0x20..=0x7e).contains(&byte) || byte >= 0x80);
    if !reason_is_valid {
        return None;
    }
    std::str::from_utf8(status).ok()?.parse::<u16>().ok()
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
}

/// A socket deadline surfaces as `TimedOut` on Linux and as `WouldBlock` on
/// macOS, so both mean the deadline ran out.
fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

fn failure_from(error: &io::Error) -> ProbeFailure {
    if is_timeout(error) {
        ProbeFailure::TimedOut
    } else {
        ProbeFailure::Unreachable
    }
}

#[cfg(test)]
#[path = "health/tests.rs"]
mod tests;
