//! Authenticated service routes and the live retained-log response.

use std::io::Write;
use std::net::TcpStream;
use std::thread;

use barge_machine::{ServiceRenew, ServiceStart, SERVICE_RENEW_SCHEMA, SERVICE_START_SCHEMA};

use super::{
    encode, method_not_allowed, peer_disconnected, run_refusal, schema_mismatch, valid_segment,
    Daemon, Handled, RouteOutcome, STREAM_POLL, STREAM_WRITE_TIMEOUT,
};
use crate::runs::{LogChunk, RunError, RunManager};

impl Daemon {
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
                self.require_no_power_countdown()?;
                let status = self.runs.start_service(request).map_err(run_refusal)?;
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

pub(super) fn stream_logs(mut stream: TcpStream, runs: &RunManager, id: &str, mut chunk: LogChunk) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let header = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    if stream.write_all(header).is_err() {
        return;
    }
    loop {
        if !chunk.bytes.is_empty()
            && (write!(stream, "{:x}\r\n", chunk.bytes.len())
                .and_then(|()| stream.write_all(&chunk.bytes))
                .and_then(|()| stream.write_all(b"\r\n"))
                .and_then(|()| stream.flush()))
            .is_err()
        {
            return;
        }
        if chunk.finished {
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
