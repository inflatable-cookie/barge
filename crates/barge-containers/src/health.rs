//! Health and readiness probes for a service a caller has started.
//!
//! The caller parses its own manifest into typed specs: a TCP address, an
//! HTTP endpoint with the statuses it accepts, or a command run on the local
//! host. This module executes one attempt at a time and reports what it
//! observed. Every attempt finishes within its own timeout.
//!
//! Network probes accept an IP address or `localhost` as their host, and as each
//! fallback host, and nothing else. Barge never resolves a name, so no lookup can
//! stall, outlive an attempt or hold a thread. A caller that has a host name
//! resolves it before it builds the spec, or per attempt through
//! [`readiness::wait_until_ready_with`]. Command output is discarded without
//! being captured, and HTTP bodies are never read.

pub mod readiness;

pub use readiness::{
    wait_until_ready, wait_until_ready_with, ReadinessBudget, ReadinessConfig, ReadinessOutcome,
    ReadinessProgress,
};

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::process::ExitStatus;
use std::time::{Duration, Instant};

use crate::transport::{LocalTransport, TransportSpec};
use crate::{Environment, Error};

/// The most bytes read while looking for the end of the HTTP status line. A
/// peer that streams past this without a line break is not answering.
const STATUS_LINE_LIMIT: usize = 512;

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
        /// An IP address or `localhost`. Other names are rejected.
        host: String,
        /// Port to connect to.
        port: u16,
    },
    /// A `GET` over HTTP/1.1 to `host:port` answers an accepted status.
    Http {
        /// An IP address or `localhost`. Other names are rejected. Sent as the
        /// `Host` header unless `host_header` is set.
        host: String,
        /// Port to connect to.
        port: u16,
        /// Request target, starting with `/`. Diagnostics show the path without
        /// its query, and `Debug` redacts the whole path.
        path: String,
        /// Statuses that count as ready.
        status: HttpStatus,
        /// The `Host` header to send instead of the connected address, for a
        /// virtual-hosted endpoint reached by IP address. Non-empty, with no
        /// spaces or control characters. Set it with
        /// [`HealthProbe::with_host_header`].
        host_header: Option<String>,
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
                host,
                port,
                status,
                host_header,
                ..
            } => f
                .debug_struct("Http")
                .field("host", host)
                .field("port", port)
                .field("path", &"<redacted>")
                .field("status", status)
                .field("host_header", host_header)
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
#[non_exhaustive]
pub struct HealthProbe {
    /// What the probe checks.
    pub kind: ProbeKind,
    /// The per-attempt deadline. Must be longer than zero.
    pub timeout: Duration,
    /// A caller-chosen name for diagnostics. Set it only to text the caller has
    /// decided is safe to show; [`describe`](Self::describe) shows it instead of
    /// the generated description.
    pub label: Option<String>,
    /// Further addresses a TCP or HTTP attempt tries, in order, after the
    /// kind's host has refused or gone unanswered, all within the attempt's
    /// timeout. Each is an IP address or `localhost`. Empty for a command probe.
    /// Set them with [`with_fallback_host`](Self::with_fallback_host).
    pub fallback_hosts: Vec<String>,
}

impl HealthProbe {
    /// Build a probe with its per-attempt timeout.
    pub fn new(kind: ProbeKind, timeout: Duration) -> Self {
        Self {
            kind,
            timeout,
            label: None,
            fallback_hosts: Vec::new(),
        }
    }

    /// Show `label` in diagnostics instead of the generated description.
    pub fn labelled(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Also try `host` within each attempt, after the probe's own host and any
    /// earlier fallback. `host` must be an IP address or `localhost`, checked
    /// when the probe is run. Only TCP and HTTP probes take fallbacks.
    pub fn with_fallback_host(mut self, host: impl Into<String>) -> Self {
        self.fallback_hosts.push(host.into());
        self
    }

    /// Send `value` as the `Host` header of an HTTP probe, instead of the
    /// connected address. Fails for any other kind, or when `value` is empty or
    /// holds a space or control character, including CR, LF and NUL.
    pub fn with_host_header(mut self, value: impl Into<String>) -> Result<Self, HealthError> {
        let ProbeKind::Http { host_header, .. } = &mut self.kind else {
            return Err(HealthError::InvalidSpec(
                "only an HTTP probe takes a host header",
            ));
        };
        let value = value.into();
        validate_host_header(&value)?;
        *host_header = Some(value);
        Ok(self)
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
    /// No connection was made: the connection was refused or reset, or no
    /// address could be used.
    Unreachable,
    /// The attempt ran past its timeout.
    TimedOut,
    /// The peer sent no complete HTTP status line before it closed, or sent
    /// something that is not one.
    NoStatusLine,
    /// The command exited unsuccessfully. `None` when a signal ended it.
    CommandFailed {
        /// The exit code, if the command exited rather than being signalled.
        code: Option<i32>,
    },
    /// A per-attempt resolver could not name a target this time, such as a
    /// failed name lookup. Only [`wait_until_ready_with`](readiness::wait_until_ready_with)
    /// reports it.
    Unresolved,
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable => f.write_str("no connection could be made"),
            Self::TimedOut => f.write_str("the attempt ran past its timeout"),
            Self::NoStatusLine => f.write_str("the peer sent no complete HTTP status line"),
            Self::Unresolved => f.write_str("no target could be resolved for the attempt"),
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
    run_attempt(probe, probe.timeout, transport)
}

/// One attempt with an already-validated probe and an explicit timeout. The
/// readiness loop uses this to cut the timeout to the time left.
pub(crate) fn run_attempt<T: CommandProbeTransport + ?Sized>(
    probe: &HealthProbe,
    timeout: Duration,
    transport: &T,
) -> Result<ProbeOutcome, HealthError> {
    match &probe.kind {
        ProbeKind::Tcp { host, port } => {
            Ok(probe_tcp(candidate_hosts(probe, host), *port, timeout))
        }
        ProbeKind::Http {
            host,
            port,
            path,
            status,
            host_header,
        } => Ok(probe_http(
            candidate_hosts(probe, host),
            *port,
            HttpRequest {
                path,
                expect: *status,
                host_header: host_header.as_deref(),
            },
            timeout,
        )),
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
        ProbeKind::Tcp { host, .. } => {
            validate_host(host)?;
            validate_fallback_hosts(probe)
        }
        ProbeKind::Http {
            host,
            path,
            status,
            host_header,
            ..
        } => {
            validate_host(host)?;
            validate_fallback_hosts(probe)?;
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
            if let Some(value) = host_header {
                validate_host_header(value)?;
            }
            Ok(())
        }
        ProbeKind::Exec { argv, .. } => {
            if !probe.fallback_hosts.is_empty() {
                return Err(HealthError::InvalidSpec(
                    "only TCP and HTTP probes take fallback hosts",
                ));
            }
            if argv.is_empty() {
                return Err(HealthError::InvalidSpec("command probe needs a program"));
            }
            Ok(())
        }
    }
}

/// Accept an IP address or `localhost`, in any case. Anything else is a host
/// name, which Barge does not resolve; the caller resolves it first.
fn validate_host(host: &str) -> Result<(), HealthError> {
    if host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    Err(HealthError::InvalidSpec(
        "probe host must be an IP address or `localhost`; resolve other names before building the probe",
    ))
}

fn validate_fallback_hosts(probe: &HealthProbe) -> Result<(), HealthError> {
    probe
        .fallback_hosts
        .iter()
        .try_for_each(|host| validate_host(host))
}

/// A `Host` value that cannot end its header line or add another: non-empty,
/// with no space or control character.
fn validate_host_header(value: &str) -> Result<(), HealthError> {
    if value.is_empty() || value.bytes().any(is_space_or_control) {
        return Err(HealthError::InvalidSpec(
            "host header must be non-empty and contain no spaces or control characters",
        ));
    }
    Ok(())
}

fn is_space_or_control(byte: u8) -> bool {
    byte <= b' ' || byte == 0x7f
}

/// The probe's own host, then its fallbacks, in the order an attempt tries them.
fn candidate_hosts<'a>(probe: &'a HealthProbe, host: &'a str) -> impl Iterator<Item = &'a str> {
    std::iter::once(host).chain(probe.fallback_hosts.iter().map(String::as_str))
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// The `Host` value for a connected address that has no override: the address
/// as written, bracketed when it is IPv6.
fn implied_host_header(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// What an HTTP attempt requests, separated from where it connects.
struct HttpRequest<'a> {
    path: &'a str,
    expect: HttpStatus,
    host_header: Option<&'a str>,
}

fn deadline_after(timeout: Duration) -> Option<Instant> {
    Instant::now().checked_add(timeout)
}

fn probe_tcp<'a>(
    hosts: impl IntoIterator<Item = &'a str>,
    port: u16,
    timeout: Duration,
) -> ProbeOutcome {
    let Some(deadline) = deadline_after(timeout) else {
        return ProbeOutcome::NotReady(ProbeFailure::TimedOut);
    };
    match connect(hosts, port, deadline) {
        Ok(_) => ProbeOutcome::Ready,
        Err(failure) => ProbeOutcome::NotReady(failure),
    }
}

fn probe_http<'a>(
    hosts: impl IntoIterator<Item = &'a str>,
    port: u16,
    request: HttpRequest<'_>,
    timeout: Duration,
) -> ProbeOutcome {
    let Some(deadline) = deadline_after(timeout) else {
        return ProbeOutcome::NotReady(ProbeFailure::TimedOut);
    };
    let (mut stream, connected) = match connect(hosts, port, deadline) {
        Ok(connection) => connection,
        Err(failure) => return ProbeOutcome::NotReady(failure),
    };
    let header = match request.host_header {
        Some(value) => value.to_owned(),
        None => implied_host_header(connected),
    };
    let bytes = format!(
        "GET {} HTTP/1.1\r\nHost: {header}\r\nConnection: close\r\n\r\n",
        request.path
    );
    if let Err(error) = write_request(&mut stream, bytes.as_bytes(), deadline) {
        return ProbeOutcome::NotReady(failure_from(&error));
    }
    let line = match read_status_line(&mut stream, deadline) {
        Ok(line) => line,
        Err(failure) => return ProbeOutcome::NotReady(failure),
    };
    match http_status(&line) {
        Some(status) if accepts(request.expect, status) => ProbeOutcome::Ready,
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

/// The addresses a validated host connects to, in the order to try them.
/// `localhost` tries the IPv4 loopback, then the IPv6 one.
fn addresses(host: &str, port: u16) -> Vec<SocketAddr> {
    if host.eq_ignore_ascii_case("localhost") {
        return vec![
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
            SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port),
        ];
    }
    host.parse::<IpAddr>()
        .map(|address| vec![SocketAddr::new(address, port)])
        .unwrap_or_default()
}

/// Connect to the first reachable address of the first host that has one,
/// sharing one deadline across every connection attempt, and return the stream
/// with the host it reached. No name is resolved: [`validate`] has already
/// accepted only addresses or `localhost`. The returned stream has no timeouts
/// set.
fn connect<'a>(
    hosts: impl IntoIterator<Item = &'a str>,
    port: u16,
    deadline: Instant,
) -> Result<(TcpStream, &'a str), ProbeFailure> {
    let mut failure = ProbeFailure::Unreachable;
    for host in hosts {
        for address in addresses(host, port) {
            let remaining = remaining(deadline).ok_or(ProbeFailure::TimedOut)?;
            match TcpStream::connect_timeout(&address, remaining) {
                Ok(stream) => return Ok((stream, host)),
                Err(error) if is_timeout(&error) => {
                    failure = ProbeFailure::TimedOut;
                }
                Err(_) => {}
            }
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
