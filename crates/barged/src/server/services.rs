//! Authenticated service routes, retained logs and raw TCP upgrades.

use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use barge_machine::{
    auth, ServiceRenew, ServiceStart, SERVICE_RENEW_SCHEMA, SERVICE_START_SCHEMA,
    SERVICE_TUNNEL_PROTOCOL,
};
use sha2::{Digest, Sha256};
use tokio::io::{copy_bidirectional, AsyncWriteExt};
use tokio::net::TcpStream as AsyncStream;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use super::{
    authenticated_json_response, encode, failure, method_not_allowed, peer_disconnected,
    response_signature_header, run_refusal, schema_mismatch, valid_segment, Daemon, Handled,
    Refusal, RequestHead, RouteOutcome, Surface, STREAM_POLL, STREAM_WRITE_TIMEOUT,
};
use crate::runs::{LogChunk, RunError, RunManager, ServiceInspector, ServiceTunnel};

const DIAL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
enum Inspection {
    Owned,
    ListenerGone,
    Unavailable,
}

fn inspection_decision(connection: bool, listener: bool, fresh: bool) -> Option<Inspection> {
    match (connection, listener, fresh) {
        (true, _, _) => Some(Inspection::Owned),
        (false, false, true) => Some(Inspection::ListenerGone),
        _ => None,
    }
}

fn confirmed_decision(connection: bool, listener: bool) -> Option<Inspection> {
    match (connection, listener) {
        (true, _) => Some(Inspection::Owned),
        (false, false) => Some(Inspection::ListenerGone),
        (false, true) => None,
    }
}

pub(super) fn connect_path(path: &str) -> Option<(&str, &str)> {
    let (id, tail) = path.strip_prefix("/v1/services/")?.split_once('/')?;
    let port = tail.strip_prefix("ports/")?.strip_suffix("/connect")?;
    (valid_segment(id) && valid_segment(port)).then_some((id, port))
}

impl Daemon {
    pub(super) fn prepare_service_tunnel(
        &self,
        head: &RequestHead,
        (peer, surface): (SocketAddr, Surface),
        id: &str,
        port: &str,
        response_mac: &mut Option<auth::ResponseMac>,
    ) -> Result<ServiceTunnel, Refusal> {
        if head.content_length != 0 {
            return Err((400, failure("bad_request", "a service upgrade has no body")));
        }
        self.auth_context()
            .authorize_caller_digest(
                &head.method,
                &head.url,
                &head.headers,
                &auth::hex(&Sha256::digest([])),
                Some(peer),
                surface,
            )?
            .authenticate_response(response_mac)?;
        if !self.runs.is_enabled() {
            return Err(run_refusal(RunError::Disabled));
        }
        if head.method != "GET" {
            return Err(method_not_allowed(head.url.clone(), &head.method));
        }
        let has_token = |name: &str, token: &str| {
            head.headers.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case(name)
                    && value
                        .split(',')
                        .any(|value| value.trim().eq_ignore_ascii_case(token))
            })
        };
        if head.version != Some(1)
            || !has_token("Connection", "Upgrade")
            || !has_token("Upgrade", SERVICE_TUNNEL_PROTOCOL)
        {
            return Err((
                400,
                failure(
                    "bad_upgrade",
                    format!("expected HTTP/1.1 Upgrade: {SERVICE_TUNNEL_PROTOCOL}"),
                ),
            ));
        }
        self.runs.service_tunnel(id, port).map_err(run_refusal)
    }

    pub(super) fn dispatch_services(
        &self,
        method: &str,
        path: &str,
        body: &str,
    ) -> Option<RouteOutcome> {
        let rest = match path {
            "/v1/services" => "",
            _ => path.strip_prefix("/v1/services/")?,
        };
        Some(self.service_route(method, path, rest, body))
    }

    fn service_route(&self, method: &str, path: &str, rest: &str, body: &str) -> RouteOutcome {
        if !self.runs.is_enabled() {
            return Err(run_refusal(RunError::Disabled));
        }
        match (method, rest) {
            ("GET", "") => {
                let list = self.runs.list_services().map_err(run_refusal)?;
                return Ok(Handled::Json(200, encode(&list)?));
            }
            ("POST", "start") => {
                let request: ServiceStart = self.document(body)?;
                if request.schema != SERVICE_START_SCHEMA {
                    return Err(schema_mismatch(SERVICE_START_SCHEMA, &request.schema));
                }
                let status =
                    self.admit(|| self.runs.start_service(request).map_err(run_refusal))?;
                return Ok(Handled::Json(202, encode(&status)?));
            }
            _ => {}
        }
        let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
        if !valid_segment(id) {
            return Err(run_refusal(RunError::NotFound(format!(
                "{path} is not an endpoint"
            ))));
        }
        let status = match (method, action) {
            ("GET", "") => self.runs.service_status(id),
            ("POST", "renew") => {
                let request: ServiceRenew = self.document(body)?;
                if request.schema != SERVICE_RENEW_SCHEMA {
                    return Err(schema_mismatch(SERVICE_RENEW_SCHEMA, &request.schema));
                }
                self.runs.renew_service(id, request.ttl_s)
            }
            ("POST", "stop") => self.runs.stop_service(id),
            ("GET", "logs") => {
                let tail = self.runs.service_log_tail(id).map_err(run_refusal)?;
                return Ok(Handled::Json(200, encode(&tail)?));
            }
            ("GET", "logs/follow") => {
                let first = self.runs.read_service_log(id, None).map_err(run_refusal)?;
                return Ok(Handled::ServiceLogs(id.to_owned(), first));
            }
            (_, "" | "renew" | "stop" | "logs" | "logs/follow") => {
                return Err(method_not_allowed(path.to_owned(), method));
            }
            _ => {
                return Err(run_refusal(RunError::NotFound(format!(
                    "{path} is not an endpoint"
                ))))
            }
        }
        .map_err(run_refusal)?;
        Ok(Handled::Json(200, encode(&status)?))
    }
}

pub(super) async fn connect(
    socket: TcpStream,
    head: RequestHead,
    tunnel: ServiceTunnel,
    mac: Option<auth::ResponseMac>,
) {
    static INSPECTIONS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slots = Arc::clone(INSPECTIONS.get_or_init(|| Arc::new(Semaphore::new(4))));
    connect_with_slots(socket, head, tunnel, slots, mac).await;
}

async fn connect_with_slots(
    socket: TcpStream,
    head: RequestHead,
    tunnel: ServiceTunnel,
    slots: Arc<Semaphore>,
    mac: Option<auth::ResponseMac>,
) {
    let Ok(mut client) = socket
        .set_nonblocking(true)
        .and_then(|()| AsyncStream::from_std(socket))
    else {
        return;
    };
    let address = tunnel.address;
    let mut stopped = tunnel.stopped.clone();
    let dial = timeout(DIAL_TIMEOUT, AsyncStream::connect(address));
    let backend = tokio::select! {
        biased;
        _ = stopped.changed() => Err((409, failure("service_not_live", "service stopped"))),
        result = dial => match result {
            Ok(Ok(backend)) => Ok(backend),
            Ok(Err(error)) => {
                if error.kind() == ErrorKind::ConnectionRefused && tunnel.group.is_some() {
                    tunnel.broken(format!("service port {} refused connections", address.port()));
                }
                Err((502, failure("service_port_unreachable", format!("cannot connect to service port: {error}"))))
            },
            Err(_) => Err((502, failure("service_port_unreachable", "connecting to the service port timed out"))),
        }
    };
    let mut backend = match backend {
        Ok(backend) => backend,
        Err((status, body)) => {
            let response = authenticated_json_response(status, &body, mac.as_ref());
            let _ = timeout(STREAM_WRITE_TIMEOUT, client.write_all(response.as_bytes())).await;
            return;
        }
    };
    if let Some(group) = tunnel.group {
        let inspection = match (backend.local_addr(), backend.peer_addr()) {
            (Ok(SocketAddr::V4(client)), Ok(SocketAddr::V4(server))) => {
                match Arc::clone(&slots).try_acquire_owned() {
                    Ok(permit) => {
                        // Local kernel reads normally finish quickly; the permit stays with
                        // the worker after a timeout, bounding any stalled inspections.
                        let lookup = tokio::task::spawn_blocking(move || {
                            let _permit = permit;
                            let deadline = std::time::Instant::now() + DIAL_TIMEOUT;
                            let mut inspector = ServiceInspector::new(group);
                            loop {
                                match inspector.inspect(server, client) {
                                    Ok((connection, listener, fresh)) => {
                                        if let Some(decision) =
                                            inspection_decision(connection, listener, fresh)
                                        {
                                            if decision != Inspection::ListenerGone {
                                                return decision;
                                            }
                                            // Child-list discovery can miss reparented group members.
                                            // Confirm once across the group before ending the service.
                                            match inspector.confirm(server, client) {
                                                Ok((connection, listener)) => {
                                                    if let Some(decision) =
                                                        confirmed_decision(connection, listener)
                                                    {
                                                        return decision;
                                                    }
                                                }
                                                Err(_) => return Inspection::Unavailable,
                                            }
                                        }
                                    }
                                    Err(_) => return Inspection::Unavailable,
                                }
                                if std::time::Instant::now() >= deadline {
                                    return Inspection::Unavailable;
                                }
                                std::thread::sleep(Duration::from_millis(20));
                            }
                        });
                        match timeout(DIAL_TIMEOUT, lookup).await {
                            Ok(Ok(result)) => result,
                            _ => Inspection::Unavailable,
                        }
                    }
                    Err(_) => Inspection::Unavailable,
                }
            }
            _ => Inspection::Unavailable,
        };
        if inspection != Inspection::Owned {
            let reason = format!(
                "service port {} connection ownership could not be verified",
                address.port()
            );
            if inspection == Inspection::ListenerGone {
                tunnel.broken(reason.clone());
            }
            let code = if inspection == Inspection::ListenerGone {
                "service_port_broken"
            } else {
                "service_port_unverified"
            };
            let response = authenticated_json_response(502, &failure(code, reason), mac.as_ref());
            let _ = timeout(STREAM_WRITE_TIMEOUT, client.write_all(response.as_bytes())).await;
            return;
        }
    }
    let relay = async {
        let signature = response_signature_header(mac.as_ref(), 101, "service-upgrade", b"");
        let upgrade = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {SERVICE_TUNNEL_PROTOCOL}\r\n{signature}\r\n"
        );
        timeout(STREAM_WRITE_TIMEOUT, client.write_all(upgrade.as_bytes())).await??;
        // A peer may pipeline binary bytes in the same read as its request.
        backend.write_all(&head.buffered[head.header_end..]).await?;
        copy_bidirectional(&mut client, &mut backend).await
    };
    tokio::select! {
        biased;
        _ = stopped.changed() => {}
        _ = relay => {}
    }
}

pub(super) fn stream_logs(
    mut stream: TcpStream,
    runs: &RunManager,
    id: &str,
    mut chunk: LogChunk,
    mac: Option<auth::ResponseMac>,
    framed: bool,
) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let frame_mac = mac.as_ref().filter(|_| framed);
    let kind = if frame_mac.is_some() {
        "service-logs/framed"
    } else {
        "service-logs"
    };
    let signature = response_signature_header(mac.as_ref(), 200, kind, b"");
    let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n{signature}Connection: close\r\n\r\n");
    if stream.write_all(header.as_bytes()).is_err() {
        return;
    }
    let mut seq = 0;
    loop {
        if !chunk.bytes.is_empty()
            && write_log_chunk(&mut stream, &chunk.bytes, frame_mac, seq).is_err()
        {
            return;
        }
        if !chunk.bytes.is_empty() {
            seq += 1;
        }
        if chunk.finished {
            if frame_mac.is_some() && write_log_chunk(&mut stream, b"", frame_mac, seq).is_err() {
                return;
            }
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
            return;
        }
        if peer_disconnected(&stream) {
            return;
        }
        if chunk.bytes.is_empty() {
            thread::sleep(STREAM_POLL);
        }
        match runs.read_service_log(id, Some(chunk.next)) {
            Ok(next) => chunk = next,
            Err(error) => {
                eprintln!("barged: service {id} log stream ended: {error:?}");
                return;
            }
        }
    }
}

fn write_log_chunk(
    stream: &mut TcpStream,
    bytes: &[u8],
    mac: Option<&auth::ResponseMac>,
    seq: u64,
) -> std::io::Result<()> {
    if let Some(mac) = mac {
        let length = u32::try_from(bytes.len())
            .map_err(std::io::Error::other)?
            .to_be_bytes();
        let tag = mac
            .sign(200, &format!("service-log/{seq}"), bytes)
            .ok_or_else(|| std::io::Error::other("cannot sign log frame"))?;
        write!(stream, "{:x}\r\n", length.len() + tag.len() + bytes.len())?;
        stream.write_all(&length)?;
        stream.write_all(tag.as_bytes())?;
    } else {
        write!(stream, "{:x}\r\n", bytes.len())?;
    }
    stream.write_all(bytes)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

#[cfg(test)]
mod inspection_tests {
    use super::*;

    #[tokio::test]
    async fn exhausted_inspections_refuse_one_tunnel_without_stopping_service() {
        use std::io::Read;
        use std::net::{Ipv4Addr, TcpListener};
        let backend = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(address) = backend.local_addr().unwrap() else {
            unreachable!()
        };
        let (tunnel, handle) = ServiceTunnel::test_live(address);
        let slots = Arc::new(Semaphore::new(4));
        let _held = Arc::clone(&slots).acquire_many_owned(4).await.unwrap();
        let front = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(front.local_addr().unwrap()).unwrap();
        let (socket, _) = front.accept().unwrap();
        let head = RequestHead {
            version: Some(1),
            method: "GET".to_owned(),
            url: "/".to_owned(),
            headers: Vec::new(),
            content_length: 0,
            buffered: Vec::new(),
            header_end: 0,
            deadline: std::time::Instant::now() + Duration::from_secs(5),
        };
        connect_with_slots(socket, head, tunnel, slots, None).await;
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(
            response.contains("502") && response.contains("service_port_unverified"),
            "{response}"
        );
        assert!(ServiceTunnel::test_is_running(&handle));
        let (mut peer, _) = backend.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn confirmed_reparented_listener_does_not_end_service() {
        assert_eq!(confirmed_decision(false, true), None);
        assert_eq!(confirmed_decision(true, true), Some(Inspection::Owned));
        assert_eq!(
            confirmed_decision(false, false),
            Some(Inspection::ListenerGone)
        );
    }

    #[test]
    fn cached_negative_does_not_break_service() {
        assert_eq!(inspection_decision(false, false, false), None);
        assert_eq!(
            inspection_decision(false, false, true),
            Some(Inspection::ListenerGone)
        );
        assert_eq!(
            inspection_decision(true, false, false),
            Some(Inspection::Owned)
        );
    }
}
