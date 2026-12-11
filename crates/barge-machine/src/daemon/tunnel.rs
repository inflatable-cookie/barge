//! The HTTP upgrade takes ownership of the TCP stream for the rest of its life.

use std::io;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use ureq::http::{header::HeaderValue, Uri};

use super::{short_request_timeout, validate_path_segment, DaemonClient};
use crate::{auth, Error, ErrorKind, Result, SERVICE_TUNNEL_PROTOCOL};

const MAX_HEADERS: u64 = 16 * 1024;
const MAX_REFUSAL: usize = 16 * 1024;

impl DaemonClient {
    /// Open one TCP connection to the named service port. The returned stream
    /// uses Tokio I/O and supports separate read and write shutdown.
    pub async fn service_connect(&self, id: &str, port: &str) -> Result<BufReader<TcpStream>> {
        validate_path_segment(id, "service id")?;
        validate_path_segment(port, "service port")?;
        let path = format!("/v1/services/{id}/ports/{port}/connect");
        let base: Uri = self
            .base
            .parse()
            .map_err(|_| Error::usage("invalid daemon HTTP base URL"))?;
        let authority = base
            .authority()
            .filter(|authority| {
                base.scheme_str() == Some("http")
                    && !authority.as_str().contains('@')
                    && base.path() == "/"
                    && base.query().is_none()
            })
            .ok_or_else(|| Error::usage("the tunnel needs a plain HTTP daemon base URL"))?;
        let host = authority.host().trim_matches(['[', ']']);
        let port = authority.port_u16().unwrap_or(80);
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: Upgrade\r\nUpgrade: {SERVICE_TUNNEL_PROTOCOL}\r\n"
        );
        let mut mac = None;
        if let (Some(key), Some(headers)) = (
            &self.key,
            self.auth_headers("GET", &path, &auth::hex(&Sha256::digest([])))?,
        ) {
            mac = Some(auth::ResponseMac::new(key, &headers.signature));
            if let Some(id) = headers.client_id {
                HeaderValue::from_str(id).map_err(|_| Error::usage("invalid paired client id"))?;
                request.push_str(&format!("{}: {id}\r\n", auth::CLIENT_ID));
            }
            request.push_str(&format!(
                "{}: {}\r\n{}: {}\r\n{}: {}\r\n",
                auth::TIMESTAMP,
                headers.timestamp,
                auth::NONCE,
                headers.nonce,
                auth::SIGNATURE,
                headers.signature
            ));
        }
        request.push_str("\r\n");

        let connected = TcpStream::connect((host, port));
        let connected = match self
            .connect_timeout
            .or_else(|| short_request_timeout(&self.base))
        {
            Some(duration) => timeout(duration, connected).await.map_err(|error| {
                Error::unsent(format!("barged at {} is unreachable: {error}", self.base))
            })?,
            None => connected.await,
        };
        let stream = connected.map_err(|error| {
            Error::unsent(format!("barged at {} is unreachable: {error}", self.base))
        })?;

        // A partial write or a lost response may have reached the daemon.
        // From here on, errors must never permit fallback to another route.
        let upgrade = self.upgrade(stream, &request, mac.as_ref());
        match short_request_timeout(&self.base) {
            Some(duration) => match timeout(duration, upgrade).await {
                Ok(result) => result,
                Err(error) => Err(self.tunnel_io(error)),
            },
            None => upgrade.await,
        }
    }

    async fn upgrade(
        &self,
        mut stream: TcpStream,
        request: &str,
        mac: Option<&auth::ResponseMac>,
    ) -> Result<BufReader<TcpStream>> {
        stream
            .write_all(request.as_bytes())
            .await
            .map_err(|error| self.tunnel_io(error))?;
        let mut stream = BufReader::new(stream);
        let response = read_head(&mut stream)
            .await
            .map_err(|error| self.tunnel_io(error))?;
        if response.status != 101 {
            let mut body = vec![0; response.length];
            stream
                .read_exact(&mut body)
                .await
                .map_err(|error| self.tunnel_io(error))?;
            let kind = if response.keepalive {
                "json/15"
            } else {
                "json"
            };
            self.verify_response_tag(mac, response.status, kind, &body, response.tag.as_deref())?;
            return Err(self.refusal(response.status, &String::from_utf8_lossy(&body)));
        }
        if !response.upgraded {
            return Err(Error::new(
                ErrorKind::UnknownState,
                format!(
                    "barged at {} returned an invalid service upgrade",
                    self.base
                ),
            ));
        }
        self.verify_response_tag(
            mac,
            response.status,
            "service-upgrade",
            b"",
            response.tag.as_deref(),
        )?;
        Ok(stream)
    }

    fn tunnel_io(&self, error: impl std::fmt::Display) -> Error {
        Error::new(
            ErrorKind::Unreachable,
            format!(
                "service tunnel handshake with {} failed: {error}",
                self.base
            ),
        )
    }
}

struct Response {
    status: u16,
    upgraded: bool,
    length: usize,
    keepalive: bool,
    tag: Option<String>,
}

async fn read_head(stream: &mut BufReader<TcpStream>) -> io::Result<Response> {
    let mut bounded = stream.take(MAX_HEADERS);
    let mut bytes = Vec::new();
    loop {
        let start = bytes.len();
        if bounded.read_until(b'\n', &mut bytes).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete HTTP response",
            ));
        }
        if &bytes[start..] == b"\r\n" {
            break;
        }
    }
    parse_head(&bytes)
}

fn parse_head(bytes: &[u8]) -> io::Result<Response> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP response");
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    if !response.parse(bytes).map_err(|_| invalid())?.is_complete() {
        return Err(invalid());
    }
    let has_token = |name: &str, token: &str| {
        response.headers.iter().any(|header| {
            header.name.eq_ignore_ascii_case(name)
                && header
                    .value
                    .split(|&byte| byte == b',')
                    .any(|value| value.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
        })
    };
    let length = response
        .headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("Content-Length"))
        .and_then(|header| std::str::from_utf8(header.value).ok())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_default()
        .min(MAX_REFUSAL);
    Ok(Response {
        status: response.code.ok_or_else(invalid)?,
        upgraded: response.version == Some(1)
            && has_token("Connection", "Upgrade")
            && has_token("Upgrade", SERVICE_TUNNEL_PROTOCOL),
        length,
        keepalive: has_token(crate::RUN_KEEPALIVE_HEADER, "15"),
        tag: response
            .headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(auth::RESPONSE_SIGNATURE))
            .map(|header| {
                std::str::from_utf8(header.value)
                    .unwrap_or_default()
                    .to_owned()
            }),
    })
}
