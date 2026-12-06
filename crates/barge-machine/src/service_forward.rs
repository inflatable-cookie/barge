//! A group of loopback listeners attached to one remote service lifetime.

use std::net::SocketAddrV4;
use std::sync::Arc;
use std::time::Duration;

use barge::run::RunOutcome;
use serde::Serialize;
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;
use tokio::task::{JoinError, JoinSet};
use tokio::time::{sleep_until, Instant};

use crate::{Error, ErrorKind, MachineLink, Result, ServicePhase, ServiceStatus};

const STATUS_INTERVAL: Duration = Duration::from_millis(500);

/// A port and the local listener that reaches it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ForwardedPort {
    /// The service's declared port name.
    pub port: String,
    /// The bound IPv4 loopback address, including a kernel-selected port.
    pub local_address: SocketAddrV4,
    /// Registered HTTPS gateway URL, when published by a running gateway host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Owns the listeners and their connection tasks. Dropping the running
/// forward closes every listener and every connection it opened.
#[derive(Debug)]
pub struct ServiceForward {
    link: Arc<MachineLink>,
    status: ServiceStatus,
    listeners: Vec<(ForwardedPort, TcpListener)>,
}

impl ServiceForward {
    /// Bind all selected ports before publishing their local addresses.
    pub async fn bind(
        link: MachineLink,
        status: ServiceStatus,
        bindings: Vec<(String, SocketAddrV4)>,
    ) -> Result<Self> {
        require_running(&status)?;
        if status.active_tunnels.is_none() {
            return Err(Error::refused(
                "the daemon does not report service tunnel support",
            ));
        }
        if bindings.is_empty() {
            return Err(Error::usage("the service has no ports to forward"));
        }
        let mut listeners = Vec::with_capacity(bindings.len());
        for (port, address) in bindings {
            if !address.ip().is_loopback() {
                return Err(Error::usage(
                    "a service forward can bind only to IPv4 loopback",
                ));
            }
            if !status
                .ports
                .iter()
                .any(|binding| binding.declared.name == port && binding.address.is_some())
            {
                return Err(Error::not_found(format!(
                    "service {} has no allocated port {port:?}",
                    status.id
                )));
            }
            let listener = TcpListener::bind(address)
                .await
                .map_err(|error| io_error(&format!("cannot bind {address}"), error))?;
            let local_address = match listener.local_addr() {
                Ok(std::net::SocketAddr::V4(address)) => address,
                Ok(_) => return Err(Error::new(ErrorKind::Io, "expected an IPv4 listener")),
                Err(error) => return Err(io_error("cannot read the local address", error)),
            };
            listeners.push((
                ForwardedPort {
                    port,
                    local_address,
                    url: None,
                },
                listener,
            ));
        }
        Ok(Self {
            link: Arc::new(link),
            status,
            listeners,
        })
    }

    /// Addresses to publish while this forward owns the listeners.
    pub fn ports(&self) -> impl Iterator<Item = &ForwardedPort> {
        self.listeners.iter().map(|(port, _)| port)
    }

    /// Serve until the service ends or its status cannot be confirmed.
    /// Individual TCP failures are reported through `connection_error`.
    pub async fn run(
        self,
        renew: bool,
        connection_error: impl Fn(&str, &Error) + Send + Sync + 'static,
    ) -> Result<()> {
        let Self {
            link,
            status,
            listeners,
        } = self;
        let mut tasks = JoinSet::new();
        let connection_error = Arc::new(connection_error);
        for (port, listener) in listeners {
            tasks.spawn(serve_port(
                Arc::clone(&link),
                status.id.clone(),
                port,
                listener,
                Arc::clone(&connection_error),
            ));
        }
        let result = tokio::select! {
            result = monitor_service(link, status, renew) => result,
            joined = tasks.join_next() => match joined {
                Some(result) => result.map_err(join_error)?,
                None => Err(Error::new(ErrorKind::Io, "service forward has no listeners")),
            }
        };
        tasks.shutdown().await;
        result
    }
}

async fn serve_port(
    link: Arc<MachineLink>,
    id: String,
    port: ForwardedPort,
    listener: TcpListener,
    connection_error: Arc<impl Fn(&str, &Error) + Send + Sync + 'static>,
) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut local, _) = accepted
                    .map_err(|error| io_error("cannot accept a local service connection", error))?;
                let (link, id, name) = (Arc::clone(&link), id.clone(), port.port.clone());
                let connection_error = Arc::clone(&connection_error);
                connections.spawn(async move {
                    match link.service_connect(&id, &name).await {
                        Ok(mut tunnel) => {
                            // A local client dropping a connection affects only that connection.
                            let _ = copy_bidirectional(&mut local, &mut tunnel.value).await;
                        }
                        Err(error) => connection_error(&name, &error),
                    }
                });
            }
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = result {
                    return Err(join_error(error));
                }
            }
        }
    }
}

async fn monitor_service(
    link: Arc<MachineLink>,
    mut status: ServiceStatus,
    renew: bool,
) -> Result<()> {
    loop {
        let renewal = renew.then(|| renewal_delay(&status)).transpose()?;
        let delay = renewal.map_or(STATUS_INTERVAL, |delay| delay.min(STATUS_INTERVAL));
        sleep_until(Instant::now() + delay).await;
        let link = Arc::clone(&link);
        let id = status.id.clone();
        let ttl = status.lease_ttl_s;
        let renewing = renewal.is_some_and(|renewal| renewal <= delay);
        status = tokio::task::spawn_blocking(move || {
            link.run(|client| {
                if renewing {
                    client.service_renew(&id, ttl)
                } else {
                    client.service_status(&id)
                }
            })
        })
        .await
        .map_err(join_error)??
        .value;
        require_running(&status)?;
    }
}

fn require_running(status: &ServiceStatus) -> Result<()> {
    if status.phase == ServicePhase::Running {
        return Ok(());
    }
    let reason = if status.lease_expired {
        "lease expired".to_owned()
    } else {
        match &status.outcome {
            Some(RunOutcome::Infrastructure { reason, .. }) => reason.clone(),
            Some(outcome) => format!("{outcome:?}"),
            None => format!("service is {:?}", status.phase),
        }
    };
    Err(Error::refused(format!("service {}: {reason}", status.id)))
}

fn renewal_delay(status: &ServiceStatus) -> Result<Duration> {
    let missing = || Error::refused("the daemon did not report service lease timing");
    let ttl = status
        .lease_ttl_s
        .filter(|&ttl| ttl > 0)
        .ok_or_else(missing)?;
    let remaining = status.lease_remaining_ms.ok_or_else(missing)?;
    Ok(Duration::from_millis(remaining).saturating_sub(Duration::from_secs(ttl) / 2))
}

fn io_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Io, format!("{context}: {error}"))
}

fn join_error(error: JoinError) -> Error {
    io_error("service forward task failed", error)
}
