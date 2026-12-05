use std::fs::{self, File};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, UdpSocket, UnixListener};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, Instant};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::control;
use crate::dns;
use crate::error::invalid;
use crate::private_state::{
    atomic_write, bind_control, parent, private_dir, try_lock, RemoveOnDrop,
};
use crate::proxy;
use crate::registration::{Registry, Shared};
use crate::{Client, Config, Endpoints, Error};

const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
const ELECTION_RETRY: Duration = Duration::from_millis(25);

/// Result of contending for the configured gateway lock.
#[derive(Debug)]
#[non_exhaustive]
pub enum Election {
    /// This process holds the lock and must run the host loop.
    Host(Box<Host>),
    /// A compatible process is already serving this gateway.
    Client(Client),
}

/// Take the host lock or connect to the winner. When the winner is starting,
/// contenders wait for the control socket or take over if it releases the lock.
pub async fn elect(mut config: Config) -> Result<Election, Error> {
    config.validate()?;
    private_dir(parent(&config.paths.lock)?)?;
    private_dir(parent(&config.paths.control)?)?;
    let deadline = Instant::now() + ELECTION_TIMEOUT;
    loop {
        if let Some(lock) = try_lock(&config.paths.lock)? {
            return Ok(Election::Host(Box::new(Host::bind(config, lock).await?)));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, Client::connect(&config.paths.control)).await {
            Ok(Ok(client)) => return Ok(Election::Client(client)),
            Ok(Err(Error::Io(error)))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::WouldBlock
                ) && !remaining.is_zero() => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "gateway host did not become ready",
                )
                .into())
            }
        }
        sleep(ELECTION_RETRY.min(remaining)).await;
    }
}

/// Elected gateway host with its lock and listeners reserved.
pub struct Host {
    _cancel: DropGuard,
    scope: Scope,
    registry: Registry,
    shared: Arc<Shared>,
    local_tlds: Vec<String>,
    listeners: Listeners,
    _socket: RemoveOnDrop,
    _snapshot: RemoveOnDrop,
    // Keep the lock through filesystem cleanup, even before serve starts.
    _lock: Arc<File>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Host")
            .field("endpoints", self.endpoints())
            .finish_non_exhaustive()
    }
}

impl Host {
    async fn bind(config: Config, lock: File) -> Result<Self, Error> {
        let lock = Arc::new(lock);
        private_dir(&config.paths.state)?;
        let (control, socket_cleanup) = bind_control(&config.paths.control).await?;
        let snapshot = config.paths.snapshot();
        let snapshot_cleanup = RemoveOnDrop(snapshot.clone());
        match fs::remove_file(&snapshot) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let dns = UdpSocket::bind(config.dns_bind)
            .await
            .map_err(|source| Error::Bind {
                service: "DNS",
                address: config.dns_bind,
                source,
            })?;
        let http = bind_tcp("HTTP", config.http_bind).await?;
        let https = bind_tcp("HTTPS", config.https_bind).await?;
        let endpoints = Endpoints {
            dns: dns.local_addr()?,
            http: http.local_addr()?,
            https: https.local_addr()?,
            control: config.paths.control.clone(),
        };

        let scope = Scope::new(lock.clone());
        let cancel = scope.cancel.clone().drop_guard();
        let shared = Arc::new(Shared::new(&config, endpoints));
        let registry = Registry::open(&config, shared.clone(), scope.clone()).await?;
        let tls = crate::tls::acceptor(shared.clone())?;
        let encoded =
            serde_json::to_vec(shared.endpoints()).map_err(|error| invalid(error.to_string()))?;
        atomic_write(&snapshot, &encoded)??;
        Ok(Self {
            _cancel: cancel,
            scope,
            registry,
            shared,
            local_tlds: config.local_tlds,
            listeners: Listeners {
                dns,
                http,
                https,
                tls,
                control,
            },
            _socket: socket_cleanup,
            _snapshot: snapshot_cleanup,
            _lock: lock,
        })
    }

    /// Bound endpoints, available before entering the host loop.
    pub fn endpoints(&self) -> &Endpoints {
        self.shared.endpoints()
    }

    /// Serve until the shutdown future resolves or a listener fails.
    /// Waits for in-flight host work to stop before releasing the lock.
    pub async fn serve(mut self, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
        let result = self.run(shutdown).await;
        self.scope.cancel.cancel();
        self.scope.tasks.close();
        self.scope.tasks.wait().await;
        result
    }

    async fn run(&mut self, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
        let (requests, incoming) = mpsc::channel(32);
        let stop = CancellationToken::new();
        let registry = self.registry.run(incoming, &stop);
        let listeners = async {
            let result = tokio::select! {
                _ = shutdown => Ok(()),
                result = self.listeners.run(&self.local_tlds, &self.shared, &self.scope, requests) => result,
            };
            stop.cancel();
            result
        };
        let (result, ()) = tokio::join!(listeners, registry);
        result
    }
}

struct Listeners {
    dns: UdpSocket,
    http: TcpListener,
    https: TcpListener,
    tls: TlsAcceptor,
    control: UnixListener,
}

impl Listeners {
    async fn run(
        &self,
        tlds: &[String],
        shared: &Arc<Shared>,
        scope: &Scope,
        requests: mpsc::Sender<control::Message>,
    ) -> Result<(), Error> {
        let control_slots = Arc::new(tokio::sync::Semaphore::new(128));
        let dns = dns::serve(&self.dns, tlds, shared);
        tokio::pin!(dns);
        loop {
            tokio::select! {
                result = &mut dns => return result.map_err(Error::from),
                connection = self.http.accept() => {
                    let (stream, peer) = connection?;
                    scope.spawn(proxy::serve(stream, peer, shared.clone(), scope.clone(), None));
                }
                connection = self.https.accept() => {
                    let (stream, peer) = connection?;
                    scope.spawn(proxy::serve(stream, peer, shared.clone(), scope.clone(), Some(self.tls.clone())));
                }
                connection = self.control.accept() => {
                    let (stream, _) = connection?;
                    if let Ok(slot) = control_slots.clone().try_acquire_owned() {
                        let sender = requests.clone();
                        scope.spawn(async move {
                            let _slot = slot;
                            if let Err(error) = control::serve_peer(stream, sender).await {
                                tracing::debug!(%error, "gateway control peer disconnected");
                            }
                        });
                    }
                }
            }
        }
    }
}

async fn bind_tcp(service: &'static str, address: SocketAddr) -> Result<TcpListener, Error> {
    TcpListener::bind(address)
        .await
        .map_err(|source| Error::Bind {
            service,
            address,
            source,
        })
}

/// Scope for connection drivers, upgraded tunnels, aliases and control peers.
#[derive(Clone, Debug)]
pub(crate) struct Scope {
    cancel: CancellationToken,
    tasks: TaskTracker,
    lock: Arc<File>,
}

impl Scope {
    fn new(lock: Arc<File>) -> Self {
        Self {
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            lock,
        }
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> JoinHandle<()> {
        let cancel = self.cancel.clone();
        let lock = self.lock.clone();
        self.tasks.spawn(async move {
            let _lock = lock;
            let _ = cancel.run_until_cancelled(task).await;
        })
    }
}

impl<F> hyper::rt::Executor<F> for Scope
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, future: F) {
        self.spawn(future);
    }
}
