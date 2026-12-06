//! Read-only network projection: gateway host state, install state, routes,
//! and active service forwards.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::time::Duration;

use barge_gateway::setup::{Resolver, ResolverAction, ResolverPlan, DEFAULT_SUFFIX, DNS_PORT};
use barge_gateway::{Client, Error as GatewayError, Paths, RouteEntry, Status};
use serde::{Deserialize, Serialize};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const BARGE_IDENTITY: &str = "barge";
const INSTALL_RECEIPT: &str = "installation.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GatewayStateView {
    pub running: bool,
    pub identity: Option<String>,
    pub hosted_by_barge: bool,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub dns: Option<String>,
    pub http: Option<String>,
    pub https: Option<String>,
    pub control: String,
    pub local_tlds: Vec<String>,
    pub route_count: usize,
    pub tls_route_count: usize,
    pub tcp_listener_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GatewayInstallView {
    pub state: &'static str,
    pub suffixes: Vec<String>,
    pub high_ports: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GatewayRouteView {
    pub name: String,
    pub upstream: Option<String>,
    pub tls: bool,
    pub url: Option<String>,
    pub tcp_bind: Option<String>,
    pub tcp_target: Option<String>,
    pub owner_tool: String,
    pub owner_token: String,
    pub checkout: Option<String>,
    pub expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceForwardView {
    pub route_name: String,
    pub service_id: String,
    pub upstream: String,
    pub url: Option<String>,
    pub expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetworkSnapshot {
    pub gateway: GatewayStateView,
    pub install: GatewayInstallView,
    pub routes: Vec<GatewayRouteView>,
    pub forwards: Vec<ServiceForwardView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkSummary {
    Checking,
    Down,
    Up {
        hosted_by_barge: bool,
        routes: usize,
    },
    Unavailable(String),
}

#[derive(Debug, Deserialize)]
struct InstallReceipt {
    #[serde(default)]
    high_ports: bool,
    #[serde(default = "default_suffixes")]
    suffixes: Vec<String>,
}

fn default_suffixes() -> Vec<String> {
    vec![DEFAULT_SUFFIX.to_owned()]
}

fn current_resolver() -> Resolver {
    #[cfg(target_os = "macos")]
    {
        Resolver::Macos
    }
    #[cfg(not(target_os = "macos"))]
    {
        Resolver::SystemdResolved
    }
}

/// Format an HTTPS URL for a TLS gateway route, omitting the port when 443.
pub fn https_url(name: &str, https_port: u16) -> String {
    if https_port == 443 {
        format!("https://{name}")
    } else {
        format!("https://{name}:{https_port}")
    }
}

/// Inspect gateway install state read-only without elevating or writing files.
pub fn inspect_install(state_dir: &Path, root: &Path) -> GatewayInstallView {
    let receipt_path = state_dir.join(INSTALL_RECEIPT);
    let receipt = match std::fs::read(&receipt_path) {
        Ok(bytes) => match serde_json::from_slice::<InstallReceipt>(&bytes) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                return GatewayInstallView {
                    state: "error",
                    suffixes: Vec::new(),
                    high_ports: false,
                    detail: Some(format!("Installation receipt is unreadable: {error}")),
                };
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return GatewayInstallView {
                state: "error",
                suffixes: Vec::new(),
                high_ports: false,
                detail: Some(format!("Could not read installation receipt: {error}")),
            };
        }
    };

    let suffixes = receipt
        .as_ref()
        .map(|item| item.suffixes.clone())
        .filter(|list| !list.is_empty())
        .unwrap_or_else(default_suffixes);
    let high_ports = receipt.as_ref().is_some_and(|item| item.high_ports);

    let plan = match ResolverPlan::new(
        root,
        current_resolver(),
        &suffixes,
        DNS_PORT,
        ResolverAction::Verify,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            return GatewayInstallView {
                state: "error",
                suffixes,
                high_ports,
                detail: Some(error.to_string()),
            };
        }
    };

    let mut present_count = 0usize;
    let mut missing = Vec::new();
    for file in plan.files() {
        match file.present() {
            Ok(true) => present_count += 1,
            Ok(false) => missing.push(file.path.display().to_string()),
            Err(error) => {
                return GatewayInstallView {
                    state: "partial",
                    suffixes,
                    high_ports,
                    detail: Some(error.to_string()),
                };
            }
        }
    }

    match (receipt.is_some(), missing.is_empty(), present_count > 0) {
        (true, true, _) => GatewayInstallView {
            state: "installed",
            suffixes,
            high_ports,
            detail: None,
        },
        (true, false, _) => GatewayInstallView {
            state: "partial",
            suffixes,
            high_ports,
            detail: Some(format!("Missing resolver file: {}", missing.join(", "))),
        },
        (false, _, true) => GatewayInstallView {
            state: "partial",
            suffixes,
            high_ports,
            detail: Some(
                "Resolver files exist without a Barge gateway installation receipt".into(),
            ),
        },
        (false, _, false) => GatewayInstallView {
            state: "not_installed",
            suffixes: Vec::new(),
            high_ports: false,
            detail: None,
        },
    }
}

fn is_not_running(error: &GatewayError) -> bool {
    matches!(
        error,
        GatewayError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
    )
}

fn gateway_state_from_status(status: &Status, control: &Path) -> GatewayStateView {
    GatewayStateView {
        running: true,
        identity: Some(status.identity.clone()),
        hosted_by_barge: status.identity == BARGE_IDENTITY,
        pid: Some(status.pid),
        uptime_secs: Some(status.uptime_secs),
        dns: Some(status.endpoints.dns.to_string()),
        http: Some(status.endpoints.http.to_string()),
        https: Some(status.endpoints.https.to_string()),
        control: control.display().to_string(),
        local_tlds: status.local_tlds.clone(),
        route_count: status.stats.routes,
        tls_route_count: status.stats.tls_routes,
        tcp_listener_count: status.stats.tcp_listeners,
        error: None,
    }
}

fn gateway_down(control: &Path, error: Option<String>) -> GatewayStateView {
    GatewayStateView {
        running: false,
        identity: None,
        hosted_by_barge: false,
        pid: None,
        uptime_secs: None,
        dns: None,
        http: None,
        https: None,
        control: control.display().to_string(),
        local_tlds: Vec::new(),
        route_count: 0,
        tls_route_count: 0,
        tcp_listener_count: 0,
        error,
    }
}

fn map_routes(
    entries: Vec<RouteEntry>,
    https_port: u16,
) -> (Vec<GatewayRouteView>, Vec<ServiceForwardView>) {
    let mut routes = Vec::with_capacity(entries.len());
    let mut forwards = Vec::new();

    for entry in entries {
        let url = entry
            .route
            .tls
            .then(|| https_url(&entry.route.name, https_port));
        if entry.route.owner.tool == BARGE_IDENTITY {
            if let Some(upstream) = &entry.route.upstream {
                forwards.push(ServiceForwardView {
                    route_name: entry.route.name.clone(),
                    service_id: entry.route.owner.token.clone(),
                    upstream: upstream.clone(),
                    url: url.clone(),
                    expires_at_ms: entry.expires_at_ms,
                });
            }
        }
        let tcp_bind = entry
            .tcp_addr
            .map(|addr| addr.to_string())
            .or_else(|| entry.route.tcp.as_ref().map(|alias| alias.bind.to_string()));
        let tcp_target = entry.route.tcp.map(|alias| alias.target);
        routes.push(GatewayRouteView {
            name: entry.route.name,
            upstream: entry.route.upstream,
            tls: entry.route.tls,
            url,
            tcp_bind,
            tcp_target,
            owner_tool: entry.route.owner.tool,
            owner_token: entry.route.owner.token,
            checkout: entry
                .route
                .owner
                .checkout
                .map(|path| path.display().to_string()),
            expires_at_ms: entry.expires_at_ms,
        });
    }

    (routes, forwards)
}

/// Read the full Network snapshot from a gateway's paths and system root.
pub async fn read_snapshot(paths: &Paths, root: &Path) -> NetworkSnapshot {
    let install = inspect_install(&paths.state, root);
    // An absent socket is normal. Metadata errors must reach the probe,
    // rather than being flattened to false by Path::exists.
    if let Ok(false) = paths.control.try_exists() {
        return NetworkSnapshot {
            gateway: gateway_down(&paths.control, None),
            install,
            routes: Vec::new(),
            forwards: Vec::new(),
        };
    }
    let probe = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut client = Client::connect(&paths.control).await?;
        let status = client.status().await?;
        let routes = client.list().await?;
        Ok::<(Status, Vec<RouteEntry>), GatewayError>((status, routes))
    })
    .await;

    match probe {
        Ok(Ok((status, entries))) => {
            let gateway = gateway_state_from_status(&status, &paths.control);
            let (routes, forwards) = map_routes(entries, status.endpoints.https.port());
            NetworkSnapshot {
                gateway,
                install,
                routes,
                forwards,
            }
        }
        Ok(Err(error)) if is_not_running(&error) => NetworkSnapshot {
            gateway: gateway_down(&paths.control, None),
            install,
            routes: Vec::new(),
            forwards: Vec::new(),
        },
        Ok(Err(error)) => NetworkSnapshot {
            gateway: gateway_down(&paths.control, Some(error.to_string())),
            install,
            routes: Vec::new(),
            forwards: Vec::new(),
        },
        Err(_) => NetworkSnapshot {
            gateway: gateway_down(
                &paths.control,
                Some("Timed out waiting for the gateway host to answer".into()),
            ),
            install,
            routes: Vec::new(),
            forwards: Vec::new(),
        },
    }
}

/// Map `service_id -> Vec<HTTPS URL>` from live gateway routes owned by Barge.
///
/// Returns `Ok(empty)` when no gateway host is running, and `Err` when the
/// gateway socket exists but could not be queried.
pub async fn service_urls_result(control: &Path) -> Result<HashMap<String, Vec<String>>, String> {
    if !control.exists() {
        return Ok(HashMap::new());
    }
    let probe = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut client = Client::connect(control).await?;
        let status = client.status().await?;
        let routes = client.list().await?;
        Ok::<(u16, Vec<RouteEntry>), GatewayError>((status.endpoints.https.port(), routes))
    })
    .await;

    let (https_port, entries) = match probe {
        Ok(Ok(pair)) => pair,
        Ok(Err(error)) if is_not_running(&error) => return Ok(HashMap::new()),
        Ok(Err(error)) => return Err(error.to_string()),
        Err(_) => return Err("Timed out waiting for the gateway host to answer".into()),
    };
    let mut urls: HashMap<String, Vec<String>> = HashMap::new();
    for entry in entries {
        if entry.route.owner.tool == BARGE_IDENTITY && entry.route.tls {
            urls.entry(entry.route.owner.token)
                .or_default()
                .push(https_url(&entry.route.name, https_port));
        }
    }
    Ok(urls)
}

/// Lightweight gateway summary for the menu bar.
pub async fn read_summary(control: &Path) -> NetworkSummary {
    if let Ok(false) = control.try_exists() {
        return NetworkSummary::Down;
    }
    let probe = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut client = Client::connect(control).await?;
        client.status().await
    })
    .await;

    match probe {
        Ok(Ok(status)) => NetworkSummary::Up {
            hosted_by_barge: status.identity == BARGE_IDENTITY,
            routes: status.stats.routes,
        },
        Ok(Err(error)) if is_not_running(&error) => NetworkSummary::Down,
        Ok(Err(error)) => NetworkSummary::Unavailable(error.to_string()),
        Err(_) => NetworkSummary::Unavailable("gateway timed out".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_url_omits_default_port() {
        assert_eq!(https_url("app.test", 443), "https://app.test");
        assert_eq!(https_url("app.test", 18443), "https://app.test:18443");
    }

    #[test]
    fn inspect_install_reports_not_installed_installed_and_partial() {
        let fixture = barge::testing::TempDir::new("network-install").unwrap();
        let state = fixture.folder("state").unwrap();
        let root = fixture.folder("root").unwrap();

        let absent = inspect_install(&state, &root);
        assert_eq!(absent.state, "not_installed");
        assert!(absent.suffixes.is_empty());

        std::fs::write(
            state.join(INSTALL_RECEIPT),
            r#"{"high_ports":false,"suffixes":["test"]}"#,
        )
        .unwrap();
        let partial = inspect_install(&state, &root);
        assert_eq!(partial.state, "partial");
        assert_eq!(partial.suffixes, vec!["test"]);
        assert!(partial.detail.is_some());

        let plan = ResolverPlan::new(
            &root,
            current_resolver(),
            &["test".to_owned()],
            DNS_PORT,
            ResolverAction::Verify,
        )
        .unwrap();
        for file in plan.files() {
            std::fs::create_dir_all(file.path.parent().unwrap()).unwrap();
            std::fs::write(&file.path, &file.contents).unwrap();
        }
        let installed = inspect_install(&state, &root);
        assert_eq!(installed.state, "installed");
        assert_eq!(installed.suffixes, vec!["test"]);
        assert!(installed.detail.is_none());
    }

    #[test]
    fn read_snapshot_reports_down_when_socket_is_absent() {
        let fixture = barge::testing::TempDir::new("network-down").unwrap();
        let state = fixture.folder("state").unwrap();
        let root = fixture.folder("root").unwrap();
        let paths = Paths::new(&state);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = runtime.block_on(read_snapshot(&paths, &root));
        assert!(!snapshot.gateway.running);
        assert!(snapshot.gateway.error.is_none());
        assert_eq!(snapshot.install.state, "not_installed");
        assert!(snapshot.routes.is_empty());
        assert!(snapshot.forwards.is_empty());
    }
}
