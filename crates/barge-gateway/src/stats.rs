use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Bound gateway listeners, also published as the readiness snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Endpoints {
    /// UDP DNS socket.
    pub dns: SocketAddr,
    /// HTTP address.
    pub http: SocketAddr,
    /// HTTPS address.
    pub https: SocketAddr,
    /// Unix control socket.
    pub control: PathBuf,
}

/// Gateway counters for the lifetime of the current host.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Stats {
    /// Number of active routes.
    pub routes: usize,
    /// Number of active TLS routes.
    pub tls_routes: usize,
    /// Number of bound TCP alias listeners.
    pub tcp_listeners: usize,
    /// DNS datagrams received.
    pub dns_queries: u64,
    /// DNS queries answered with a loopback address.
    pub dns_resolved: u64,
    /// HTTP requests received, including HTTPS requests after termination.
    pub http_requests: u64,
    /// Upstream HTTP responses received.
    pub proxied_requests: u64,
    /// HTTP requests for an unregistered name.
    pub no_route_requests: u64,
    /// Upstream connection or response errors.
    pub upstream_errors: u64,
    /// Successful WebSocket upgrade responses.
    pub websocket_upgrades: u64,
}

/// Current host identity, bound listeners and gateway statistics.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Status {
    /// Host label supplied by the embedding tool.
    pub identity: String,
    /// Process ID of the host.
    pub pid: u32,
    /// Library version of the host.
    pub version: String,
    /// Version of the control protocol.
    pub protocol_version: u32,
    /// Time since this host started, in seconds.
    pub uptime_secs: u64,
    /// Bound listener addresses.
    pub endpoints: Endpoints,
    /// Configured local DNS suffixes, in declaration order.
    #[serde(default)]
    pub local_tlds: Vec<String>,
    /// Current route and traffic statistics.
    pub stats: Stats,
}

#[derive(Debug)]
pub(crate) struct Counters {
    pub(crate) started: Instant,
    pub(crate) dns_queries: AtomicU64,
    pub(crate) dns_resolved: AtomicU64,
    pub(crate) http_requests: AtomicU64,
    pub(crate) proxied_requests: AtomicU64,
    pub(crate) no_route_requests: AtomicU64,
    pub(crate) upstream_errors: AtomicU64,
    pub(crate) websocket_upgrades: AtomicU64,
}

impl Counters {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            dns_queries: AtomicU64::new(0),
            dns_resolved: AtomicU64::new(0),
            http_requests: AtomicU64::new(0),
            proxied_requests: AtomicU64::new(0),
            no_route_requests: AtomicU64::new(0),
            upstream_errors: AtomicU64::new(0),
            websocket_upgrades: AtomicU64::new(0),
        }
    }

    pub(crate) fn snapshot(&self, routes: usize, tls_routes: usize, tcp_listeners: usize) -> Stats {
        Stats {
            routes,
            tls_routes,
            tcp_listeners,
            dns_queries: self.dns_queries.load(Relaxed),
            dns_resolved: self.dns_resolved.load(Relaxed),
            http_requests: self.http_requests.load(Relaxed),
            proxied_requests: self.proxied_requests.load(Relaxed),
            no_route_requests: self.no_route_requests.load(Relaxed),
            upstream_errors: self.upstream_errors.load(Relaxed),
            websocket_upgrades: self.websocket_upgrades.load(Relaxed),
        }
    }
}
