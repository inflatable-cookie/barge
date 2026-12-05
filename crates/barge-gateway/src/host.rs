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
const RECEIVE_RETRY: Duration = Duration::from_millis(100);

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

    /// Serve until the shutdown future resolves. Runtime listener errors are
    /// logged and retried while the host retains its lock.
    /// Waits for in-flight host work to stop before releasing the lock.
    pub async fn serve(mut self, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
        self.run(shutdown).await;
        self.scope.cancel.cancel();
        self.scope.tasks.close();
        self.scope.tasks.wait().await;
        Ok(())
    }

    async fn run(&mut self, shutdown: impl Future<Output = ()>) {
        let (requests, incoming) = mpsc::channel(32);
        let stop = CancellationToken::new();
        let registry = self.registry.run(incoming, &stop);
        let listeners = async {
            tokio::select! {
                _ = shutdown => {},
                () = self.listeners.run(&self.local_tlds, &self.shared, &self.scope, requests) => {},
            }
            stop.cancel();
        };
        tokio::join!(listeners, registry);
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
    ) {
        tokio::join!(
            dns::serve(&self.dns, tlds, shared),
            serve_proxy(&self.http, "HTTP", shared, scope, None),
            serve_proxy(&self.https, "HTTPS", shared, scope, Some(&self.tls)),
            self.serve_control(scope, requests),
        );
    }

    async fn serve_control(&self, scope: &Scope, requests: mpsc::Sender<control::Message>) {
        let control_slots = Arc::new(tokio::sync::Semaphore::new(128));
        loop {
            let (stream, _) = receive_with_retry("control", || self.control.accept()).await;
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

async fn serve_proxy(
    listener: &TcpListener,
    service: &str,
    shared: &Arc<Shared>,
    scope: &Scope,
    tls: Option<&TlsAcceptor>,
) {
    loop {
        let (stream, peer) = receive_with_retry(service, || listener.accept()).await;
        scope.spawn(proxy::serve(
            stream,
            peer,
            shared.clone(),
            scope.clone(),
            tls.cloned(),
        ));
    }
}

/// Each listener keeps its own retry delay so a busy or failing sibling
/// cannot restart its delay or block it from receiving traffic.
pub(crate) async fn receive_with_retry<T, F>(service: &str, mut receive: impl FnMut() -> F) -> T
where
    F: Future<Output = io::Result<T>>,
{
    loop {
        match receive().await {
            Ok(value) => return value,
            Err(error) => retry_after_receive_error(service, &error).await,
        }
    }
}

pub(crate) async fn retry_after_receive_error(service: &str, error: &io::Error) {
    tracing::warn!(service, %error, "gateway listener receive failed");
    sleep(RECEIVE_RETRY).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn listener_retries_after_accept_errors() {
        let start = Instant::now();
        let mut attempts = 0;
        let accepted = receive_with_retry("test", || {
            attempts += 1;
            std::future::ready(match attempts {
                1 => Err(io::Error::from_raw_os_error(libc::ECONNABORTED)),
                2 => Err(io::Error::from_raw_os_error(libc::EMFILE)),
                _ => Ok("connected"),
            })
        })
        .await;
        assert_eq!(accepted, "connected");
        assert_eq!(attempts, 3);
        assert_eq!(start.elapsed(), RECEIVE_RETRY * 2);
    }
}
