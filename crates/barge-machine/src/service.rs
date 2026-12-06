//! Versioned service documents and direct daemon operations.

use std::io::Read;
use std::net::SocketAddrV4;

use barge::run::RunOutcome;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::daemon::DaemonClient;
use crate::{Result, RunStartRequest};

/// Schema for service start requests.
pub const SERVICE_START_SCHEMA: &str = "barge.service-start/1";
/// Schema for service receipts and status.
pub const SERVICE_STATUS_SCHEMA: &str = "barge.service-status/1";
/// Schema for the live service list.
pub const SERVICE_LIST_SCHEMA: &str = "barge.service-list/1";
/// Schema for service renewal requests.
pub const SERVICE_RENEW_SCHEMA: &str = "barge.service-renew/1";
/// Schema for the service log tail.
pub const SERVICE_LOG_SCHEMA: &str = "barge.service-log/1";
/// HTTP/1.1 upgrade token for the raw TCP service tunnel.
pub const SERVICE_TUNNEL_PROTOCOL: &str = "barge-tunnel/1";

/// A named TCP port requested by the caller.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServicePort {
    /// A name used to identify the port in status and the host environment.
    pub name: String,
    /// The port inside the container.
    pub port: u16,
}

/// One declaration and the host address assigned to it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ServiceBinding {
    /// The original port declaration.
    #[serde(flatten)]
    pub declared: ServicePort,
    /// The host-side IPv4 loopback address, once assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<SocketAddrV4>,
}

/// Start a leased service using a prepared version 2 run request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceStart {
    /// Versioned schema identifier.
    pub schema: String,
    /// The version 2 execution and source configuration.
    pub run: RunStartRequest,
    /// Lease in seconds, or the daemon default when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_s: Option<u64>,
    /// The service’s port declarations or their assigned bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<ServicePort>,
    /// Optional DNS-label name for gateway route registration and display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ServiceStart {
    /// Build a versioned start request.
    pub fn new(run: RunStartRequest, ttl_s: Option<u64>, ports: Vec<ServicePort>) -> Self {
        Self {
            schema: SERVICE_START_SCHEMA.to_owned(),
            run,
            ttl_s,
            ports,
            name: None,
        }
    }

    /// Attach a DNS-label service name.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// SHA-256 digest binding sealed credentials to this request's service
    /// kind, lease and declared ports as well as the underlying run.
    pub fn request_digest(&self) -> String {
        let mut canonical = self.clone();
        canonical.run.sealed_secrets = None;
        let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
        format!("sha256:{}", crate::auth::hex(&Sha256::digest(bytes)))
    }
}

/// Where the service is in its lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServicePhase {
    /// The daemon accepted the request and is launching it.
    Starting,
    /// The command launched and its port allocations are available.
    Running,
    /// Cancellation is underway and the service still holds its slot.
    Stopping,
    /// The service has ended and its cleanup outcome is available.
    Finished,
    /// A phase introduced by a newer daemon.
    #[serde(other)]
    Unknown,
}

/// Status of one accepted service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    /// Versioned schema identifier.
    pub schema: String,
    /// The service ID, shared with the underlying run.
    pub id: String,
    /// Optional DNS-label service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The current lifecycle phase.
    pub phase: ServicePhase,
    /// Lease deadline expressed as Unix milliseconds.
    pub lease_until_unix_ms: u64,
    /// Duration of the current lease, if reported by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_ttl_s: Option<u64>,
    /// Time left on the daemon's monotonic clock when it reported status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_remaining_ms: Option<u64>,
    /// The service’s port declarations or their assigned bindings.
    pub ports: Vec<ServiceBinding>,
    /// Tunnels currently using a connection slot, if reported by the daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tunnels: Option<usize>,
    /// Whether lease expiry initiated the stop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lease_expired: bool,
    /// The run outcome once the service finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
}

/// Service capacity and the services that currently occupy it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceList {
    /// Versioned schema identifier.
    pub schema: String,
    /// Concurrent service capacity.
    pub max_services: u32,
    /// Accepted services whose cleanup is still pending.
    pub services: Vec<ServiceStatus>,
}

/// Reset a live service’s lease from the time of renewal.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceRenew {
    /// Versioned schema identifier.
    pub schema: String,
    /// Lease in seconds, or the daemon default when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_s: Option<u64>,
}

/// Tail of the combined redacted stdout and stderr.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceLog {
    /// Versioned schema identifier.
    pub schema: String,
    /// Base64-encoded log bytes.
    pub content_base64: String,
}

impl DaemonClient {
    /// Accept a prepared v2 run as a service. Port addresses become available
    /// on the status when the service process has launched.
    pub fn service_start(&self, request: &ServiceStart) -> Result<ServiceStatus> {
        self.service_post("/v1/services/start", request, SERVICE_STATUS_SCHEMA)
    }

    /// List live services and their capacity.
    pub fn service_list(&self) -> Result<ServiceList> {
        self.service_get("/v1/services", SERVICE_LIST_SCHEMA)
    }

    /// Fetch the current or retained terminal service status.
    pub fn service_status(&self, id: &str) -> Result<ServiceStatus> {
        let status = self.service_get(&path(id, "")?, SERVICE_STATUS_SCHEMA)?;
        checked_status(id, status)
    }

    /// Reset the lease of a live service.
    pub fn service_renew(&self, id: &str, ttl_s: Option<u64>) -> Result<ServiceStatus> {
        let request = ServiceRenew {
            schema: SERVICE_RENEW_SCHEMA.to_owned(),
            ttl_s,
        };
        let status = self.service_post(&path(id, "/renew")?, &request, SERVICE_STATUS_SCHEMA)?;
        checked_status(id, status)
    }

    /// Request service cancellation.
    pub fn service_stop(&self, id: &str) -> Result<ServiceStatus> {
        self.service_post(&path(id, "/stop")?, &(), SERVICE_STATUS_SCHEMA)
    }

    /// Fetch the retained tail of a service’s log.
    pub fn service_logs(&self, id: &str) -> Result<ServiceLog> {
        self.service_get(&path(id, "/logs")?, SERVICE_LOG_SCHEMA)
    }

    /// Replay the log tail and stream new bytes until the service stops or
    /// the caller drops the reader.
    pub fn service_follow_logs(&self, id: &str) -> Result<impl Read + use<>> {
        self.service_log_stream(&path(id, "/logs/follow")?)
    }
}

fn checked_status(id: &str, status: ServiceStatus) -> Result<ServiceStatus> {
    if status.id == id {
        Ok(status)
    } else {
        Err(crate::Error::after_response(
            crate::ErrorKind::UnknownState,
            "daemon returned status for a different service",
        ))
    }
}

fn path(id: &str, suffix: &str) -> Result<String> {
    crate::daemon::validate_path_segment(id, "service id")?;
    Ok(format!("/v1/services/{id}{suffix}"))
}

/// Validate an explicit service name as a single DNS label and return its
/// lowercase form.
pub fn validate_service_name(raw: &str) -> Result<String> {
    let valid = (1..=63).contains(&raw.len())
        && !raw.starts_with('-')
        && !raw.ends_with('-')
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if valid {
        Ok(raw.to_ascii_lowercase())
    } else {
        Err(crate::Error::usage(format!(
            "invalid service name {raw:?}: expected a DNS label (1-63 letters, digits or hyphens, not starting or ending with a hyphen)"
        )))
    }
}

/// Sanitize a checkout directory, machine or port name into a valid DNS label.
pub fn sanitize_service_name(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 63 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "service".to_owned()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn service_name_validation_and_sanitization() {
        assert_eq!(validate_service_name("proof").unwrap(), "proof");
        assert_eq!(validate_service_name("My-App-2").unwrap(), "my-app-2");
        assert_eq!(
            validate_service_name(&"a".repeat(63)).unwrap(),
            "a".repeat(63)
        );
        for bad in [
            "",
            "-bad",
            "bad-",
            "bad.name",
            "bad_name",
            "bad/name",
            &"a".repeat(64),
        ] {
            assert!(
                validate_service_name(bad).is_err(),
                "expected err for {bad:?}"
            );
        }

        assert_eq!(sanitize_service_name("My_Repo.v2"), "my-repo-v2");
        assert_eq!(sanitize_service_name("  Foo  Bar! "), "foo-bar");
        assert_eq!(sanitize_service_name("---"), "service");
        let long = format!("{}-{}", "a".repeat(62), "b");
        assert_eq!(sanitize_service_name(&long), "a".repeat(62));
        assert!(validate_service_name(&sanitize_service_name(&long)).is_ok());
    }

    #[test]
    fn older_service_start_and_status_wire_compatibility() {
        let legacy_start = serde_json::json!({
            "schema": SERVICE_START_SCHEMA,
            "run": {
                "schema": crate::RUN_START_REQUEST_SCHEMA,
                "request_id": "req-1",
                "repo": "https://example.invalid/repo.git",
                "base": "deadbeef",
                "expected_tree": "cafebabe",
                "command": ["true"],
                "env": BTreeMap::<String, String>::new(),
                "budget_ms": 0,
                "slot": 0,
                "owner": {"checkout": "/tmp/repo"}
            }
        });
        let parsed: ServiceStart = serde_json::from_value(legacy_start).unwrap();
        assert_eq!(parsed.name, None);

        let named = parsed.clone().with_name("proof");
        assert_ne!(parsed.request_digest(), named.request_digest());

        let legacy_status = serde_json::json!({
            "schema": SERVICE_STATUS_SCHEMA,
            "id": "svc-1",
            "phase": "running",
            "lease_until_unix_ms": 1000,
            "ports": []
        });
        let status: ServiceStatus = serde_json::from_value(legacy_status).unwrap();
        assert_eq!(status.name, None);
    }
}
