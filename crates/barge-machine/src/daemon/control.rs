//! The client end of `barged`'s local control socket, where someone on the
//! daemon's own machine approves a pairing without being paired.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use super::{build_agent, DaemonClient, TIMEOUT};
use crate::{Error, ErrorKind, Result};

/// The socket's file name inside `barged`'s state directory.
pub const CONTROL_SOCKET_NAME: &str = "control.sock";
/// The largest response read from the socket.
const MAX_RESPONSE: u64 = 1 << 20;

/// Where a `barged` run by this account puts its socket when its config sets no
/// `state_dir` or `control.socket`.
pub fn default_control_socket() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let state = set("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| set("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    Some(state.join("barged").join(CONTROL_SOCKET_NAME))
}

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
