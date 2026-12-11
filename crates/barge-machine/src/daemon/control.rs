//! The client end of `barged`'s local control socket, where someone on the
//! daemon's own machine approves a pairing without being paired.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs, UdpSocket};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use super::{build_agent, DaemonClient, TIMEOUT};
use crate::{ControlSocketLocation, Error, ErrorKind, Machine, Result, CONTROL_SOCKET_SCHEMA};

/// The socket's file name inside `barged`'s state directory.
pub const CONTROL_SOCKET_NAME: &str = "control.sock";
/// Where `barged` says where its control socket is.
const CONTROL_LOCATION_PATH: &str = "/v1/control-socket";
/// The largest response read from the socket.
const MAX_RESPONSE: u64 = 1 << 20;

impl DaemonClient {
    /// A client for the control socket at `path`. The socket serves only the
    /// pairing calls: [`pending_pairs`](Self::pending_pairs),
    /// [`approve_pair`](Self::approve_pair) and [`deny_pair`](Self::deny_pair).
    pub fn control(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            agent: build_agent(None),
            connect_timeout: None,
            base: format!("control socket {}", path.display()),
            client_id: None,
            key: None,
            socket: Some(path),
        }
    }

    /// The client that decides `machine`'s pairings for a caller that is not
    /// paired with it: the control socket when its daemon runs on this
    /// machine, wherever that daemon was configured to put it. Otherwise the
    /// LAN route, which the daemon refuses unsigned.
    pub fn for_local_approval(machine: &Machine) -> Self {
        let lan = Self::for_lan_unauthenticated(machine);
        // Checked here as well as by the daemon, so another host's answer can
        // never send this caller to a socket on this one.
        if !names_this_machine(machine.hostname()) {
            return lan;
        }
        match lan.control_socket_location() {
            Ok(socket) => Self::control(socket),
            Err(_) => lan,
        }
    }

    fn control_socket_location(&self) -> Result<PathBuf> {
        let (status, body) = self.get(CONTROL_LOCATION_PATH, false)?;
        self.decode::<ControlSocketLocation>(status, &body, CONTROL_SOCKET_SCHEMA)
            .map(|location| location.socket)
    }

    /// One request and its response over the socket.
    pub(super) fn exchange(
        &self,
        socket: &Path,
        method: &str,
        path: &str,
        body: &str,
    ) -> Result<(u16, String)> {
        let unreachable =
            |error: std::io::Error| format!("barged at {} is unreachable: {error}", self.base);
        let mut stream =
            UnixStream::connect(socket).map_err(|error| Error::unsent(unreachable(error)))?;
        let sent = |error| Error::new(ErrorKind::Unreachable, unreachable(error));
        stream.set_read_timeout(Some(TIMEOUT)).map_err(sent)?;
        stream.set_write_timeout(Some(TIMEOUT)).map_err(sent)?;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        // A daemon that refuses the caller answers without reading, so a failed
        // write or a reset still leaves an answer to read.
        let written = stream.write_all(request.as_bytes());
        let mut response = Vec::new();
        let read = (&mut stream).take(MAX_RESPONSE).read_to_end(&mut response);
        parse_response(&response).ok_or_else(|| {
            sent(written.err().or_else(|| read.err()).unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "incomplete response")
            }))
        })
    }
}

/// Whether `host` resolves to this machine.
fn names_this_machine(host: &str) -> bool {
    (host.trim_matches(['[', ']']), 0)
        .to_socket_addrs()
        .is_ok_and(|mut addresses| addresses.any(|address| is_this_machine(address.ip())))
}

fn is_this_machine(ip: IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    // Connecting UDP sends nothing, and the source the system picks to reach
    // one of this machine's own addresses is that address.
    !ip.is_unspecified()
        && UdpSocket::bind((any, 0))
            .and_then(|socket| {
                socket.connect((ip, 9))?;
                socket.local_addr()
            })
            .is_ok_and(|local| local.ip() == ip)
}

/// The status and body of a complete response.
fn parse_response(response: &[u8]) -> Option<(u16, String)> {
    let text = std::str::from_utf8(response).ok()?;
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let length: usize = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))?
        .1
        .trim()
        .parse()
        .ok()?;
    (body.len() == length).then(|| (status, body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machines_addresses_count_as_this_machine() {
        for host in ["localhost", "127.0.0.1", "127.0.1.1", "[::1]"] {
            assert!(names_this_machine(host), "{host}");
        }
        // Documentation addresses, which no machine here holds.
        for host in [
            "192.0.2.1",
            "198.51.100.7",
            "0.0.0.0",
            "no-such-host.invalid",
        ] {
            assert!(!names_this_machine(host), "{host}");
        }
        // This machine's own routable address, where it has one.
        let own = UdpSocket::bind("0.0.0.0:0").and_then(|socket| {
            socket.connect("192.0.2.1:9")?;
            socket.local_addr()
        });
        if let Ok(own) = own {
            assert!(names_this_machine(&own.ip().to_string()), "{own}");
        }
    }

    #[test]
    fn only_a_complete_response_is_an_answer() {
        let whole = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(parse_response(whole), Some((403, "{}".to_string())));
        assert_eq!(parse_response(&whole[..whole.len() - 1]), None);
        assert_eq!(parse_response(b""), None);
    }

    #[test]
    fn an_absent_socket_is_unreachable_and_nothing_was_sent() {
        let temp = barge::testing::TempDir::new("ctl").unwrap();
        let error = DaemonClient::control(temp.child("none"))
            .pending_pairs()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unreachable);
    }
}
