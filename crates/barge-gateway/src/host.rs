use std::fs::{self, File};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::{TcpListener, UdpSocket, UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::control;
use crate::dns;
use crate::error::invalid;
use crate::listener_handoff as rights;
use crate::private_state::{
    atomic_write, bind_control, parent, private_dir, try_lock, RemoveOnDrop,
};
use crate::proxy;
use crate::registration::{Pause, Registry, Shared};
use crate::{Client, Config, Endpoints, Error, PROTOCOL_VERSION};

const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
const ELECTION_RETRY: Duration = Duration::from_millis(25);
const RECEIVE_RETRY: Duration = Duration::from_millis(100);
const MAX_RECEIVE_RETRY: Duration = Duration::from_secs(5);
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const HANDOFF_DRAIN: Duration = Duration::from_secs(30);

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
    elect_host(&mut config, false).await
}

/// Take over a running host's listeners or bind new ones if it has stopped.
/// The running host must understand handoff and use an equal or older protocol.
pub async fn elect_replacing(mut config: Config) -> Result<Election, Error> {
    elect_host(&mut config, true).await
}

async fn elect_host(config: &mut Config, replace: bool) -> Result<Election, Error> {
    config.validate()?;
    private_dir(parent(&config.paths.lock)?)?;
    private_dir(parent(&config.paths.control)?)?;
    let deadline = tokio::time::Instant::now() + ELECTION_TIMEOUT;
    let _transition =
        election_deadline(deadline, wait_for_lock(&config.paths.transition_lock())).await?;
    match election_deadline(deadline, contend(config, replace)).await? {
        Contender::Host { lock, handed } => Ok(Election::Host(Box::new(
            Host::bind(config, lock, handed).await?,
        ))),
        Contender::Client(client) => Ok(Election::Client(client)),
    }
}

async fn election_deadline<T>(
    deadline: tokio::time::Instant,
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::time::timeout_at(deadline, operation)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "gateway election timed out"))?
}

enum Contender {
    Host {
        lock: File,
        handed: Option<DataListeners>,
    },
    Client(Client),
}

async fn contend(config: &Config, replace: bool) -> Result<Contender, Error> {
    loop {
        if let Some(lock) = try_lock(&config.paths.lock)? {
            return Ok(Contender::Host { lock, handed: None });
        }
        let result = if replace {
            request_handoff(config).await.map(Ok)
        } else {
            Client::connect(&config.paths.control).await.map(Err)
        };
        match result {
            Ok(Ok(listeners)) => {
                let lock = wait_for_lock(&config.paths.lock).await?;
                return Ok(Contender::Host {
                    lock,
                    handed: Some(listeners),
                });
            }
            Ok(Err(client)) => return Ok(Contender::Client(client)),
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::WouldBlock
                ) =>
            {
                sleep(ELECTION_RETRY).await
            }
            Err(error) => return Err(error),
        }
    }
}

async fn wait_for_lock(path: &std::path::Path) -> Result<File, Error> {
    loop {
        if let Some(lock) = try_lock(path)? {
            return Ok(lock);
        }
        sleep(ELECTION_RETRY).await;
    }
}

fn state_identity(path: &std::path::Path) -> io::Result<(u64, u64)> {
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

async fn request_handoff(config: &Config) -> Result<DataListeners, Error> {
    let state = state_identity(&config.paths.state)?;
    let (mut stream, host) = control::handshake(
        &config.paths.control,
        control::Hello {
            version: PROTOCOL_VERSION,
            replace: true,
            state: Some(state),
        },
    )
    .await?;
    if host.version > PROTOCOL_VERSION {
        return Err(Error::Incompatible {
            client: PROTOCOL_VERSION,
            host: host.version,
        });
    }
    if !host.replace {
        return Err(Error::Protocol(format!(
            "gateway host version {} refused listener handoff; check protocol and state directory",
            host.version
        )));
    }
    let [dns, http, https] = stream
        .async_io(Interest::READABLE, || rights::receive(stream.as_raw_fd()))
        .await?;
    let dns = UdpSocket::from_std(rights::udp(dns, config.dns_bind)?)?;
    let http = TcpListener::from_std(rights::tcp(http, config.http_bind)?)?;
    let https = TcpListener::from_std(rights::tcp(https, config.https_bind)?)?;
    if http.local_addr()? == https.local_addr()? {
        return Err(Error::Protocol(
            "handoff returned the same TCP endpoint twice".to_owned(),
        ));
    }
    stream.write_u8(rights::ADOPTED).await?;
    Ok(DataListeners { dns, http, https })
}

/// Elected gateway host with its lock and listeners reserved.
pub struct Host {
    _cancel: DropGuard,
    scope: Scope,
    data_cancel: Option<DropGuard>,
    data_scope: Scope,
    registry: Registry,
    shared: Arc<Shared>,
    local_tlds: Vec<String>,
    idle_grace: Option<Duration>,
    state: (u64, u64),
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
    async fn bind(
        config: &Config,
        lock: File,
        handed: Option<DataListeners>,
    ) -> Result<Self, Error> {
        let lock = Arc::new(lock);
        private_dir(&config.paths.state)?;
        let state = state_identity(&config.paths.state)?;
        let (control, socket_cleanup) = bind_control(&config.paths.control).await?;
        let snapshot = config.paths.snapshot();
        let snapshot_cleanup = RemoveOnDrop(snapshot.clone());
        match fs::remove_file(&snapshot) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let data = match handed {
            Some(listeners) => listeners,
            None => DataListeners::bind(config).await?,
        };
        let endpoints = Endpoints {
            dns: data.dns.local_addr()?,
            http: data.http.local_addr()?,
            https: data.https.local_addr()?,
            control: config.paths.control.clone(),
        };

        let scope = Scope::new(Some(lock.clone()));
        let cancel = scope.cancel.clone().drop_guard();
        let data_scope = Scope::new(None);
        let data_cancel = Some(data_scope.cancel.clone().drop_guard());
        let shared = Arc::new(Shared::new(config, endpoints));
        let registry =
            Registry::open(config, shared.clone(), scope.clone(), data_scope.clone()).await?;
        let tls = crate::tls::acceptor(shared.clone())?;
        let encoded =
            serde_json::to_vec(shared.endpoints()).map_err(|error| invalid(error.to_string()))?;
        atomic_write(&snapshot, &encoded)??;
        Ok(Self {
            _cancel: cancel,
            scope,
            data_cancel,
            data_scope,
            registry,
            shared,
            local_tlds: config.local_tlds.clone(),
            idle_grace: config.idle_grace,
            state,
            listeners: Listeners { data, tls, control },
            _socket: socket_cleanup,
            _snapshot: snapshot_cleanup,
            _lock: lock,
        })
    }

    /// Bound endpoints, available before entering the host loop.
    pub fn endpoints(&self) -> &Endpoints {
        self.shared.endpoints()
    }

    /// Serve until shutdown, idle expiry, or a successful listener handoff.
    /// On handoff, allow accepted proxy connections to drain for up to 30 seconds.
    pub async fn serve(mut self, shutdown: impl Future<Output = ()>) {
        let data = self.data_scope.clone();
        let _cancel_data = self.data_cancel.take();
        let handed_off = self.run(shutdown, &data).await;
        self.scope.cancel.cancel();
        self.scope.tasks.close();
        self.scope.tasks.wait().await;
        // Control, aliases and durable-state ownership end before the successor
        // starts. Already accepted HTTP/TLS connections only read the old table.
        drop(self);
        if handed_off {
            data.tasks.close();
            let _ = timeout(HANDOFF_DRAIN, data.tasks.wait()).await;
        }
        data.cancel.cancel();
        data.tasks.close();
        data.tasks.wait().await;
    }

    async fn run(&mut self, shutdown: impl Future<Output = ()>, data: &Scope) -> bool {
        let (requests, incoming) = mpsc::channel(32);
        let (handoff, mut transitions) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let (pause, pauses) = mpsc::channel(1);
        let registry = self.registry.run(incoming, pauses, &stop, self.idle_grace);
        let listeners = async {
            let handed_off = tokio::select! {
                _ = shutdown => false,
                _ = stop.cancelled() => false,
                () = self.listeners.data.serve(&self.local_tlds, &self.shared, data, &self.listeners.tls) => false,
                () = self.listeners.serve_control(&self.scope, requests, handoff, self.state, &stop) => false,
                () = self.listeners.data.transfer(&mut transitions, pause, &stop) => true,
            };
            stop.cancel();
            handed_off
        };
        let (handed_off, ()) = tokio::join!(listeners, registry);
        handed_off
    }
}

struct Listeners {
    data: DataListeners,
    tls: TlsAcceptor,
    control: UnixListener,
}

impl Listeners {
    async fn serve_control(
        &self,
        scope: &Scope,
        requests: mpsc::Sender<control::Message>,
        handoff: mpsc::Sender<UnixStream>,
        state: (u64, u64),
        stop: &CancellationToken,
    ) {
        let control_slots = Arc::new(tokio::sync::Semaphore::new(128));
        loop {
            let (stream, _) = receive_with_retry("control", || self.control.accept()).await;
            if let Ok(slot) = control_slots.clone().try_acquire_owned() {
                let sender = requests.clone();
                let handoff = handoff.clone();
                let stop = stop.clone();
                scope.spawn(async move {
                    let _slot = slot;
                    if let Err(error) =
                        control::serve_peer(stream, sender, handoff, state, stop).await
                    {
                        tracing::debug!(%error, "gateway control peer disconnected");
                    }
                });
            }
        }
    }
}

struct DataListeners {
    dns: UdpSocket,
    http: TcpListener,
    https: TcpListener,
}

impl DataListeners {
    async fn bind(config: &Config) -> Result<Self, Error> {
        let dns = UdpSocket::bind(config.dns_bind)
            .await
            .map_err(|source| Error::Bind {
                service: "DNS",
                address: config.dns_bind,
                source,
            })?;
        #[cfg(target_os = "macos")]
        if config.use_bind_broker {
            let (http, https) =
                crate::bind_broker::request(config.http_bind, config.https_bind).await?;
            return Ok(Self { dns, http, https });
        }
        let http = bind_tcp("HTTP", config.http_bind).await?;
        let https = bind_tcp("HTTPS", config.https_bind).await?;
        Ok(Self { dns, http, https })
    }

    async fn serve(&self, tlds: &[String], shared: &Arc<Shared>, scope: &Scope, tls: &TlsAcceptor) {
        tokio::join!(
            dns::serve(&self.dns, tlds, shared),
            serve_proxy(&self.http, "HTTP", shared, scope, None),
            serve_proxy(&self.https, "HTTPS", shared, scope, Some(tls)),
        );
    }

    async fn transfer(
        &self,
        transitions: &mut mpsc::Receiver<UnixStream>,
        pauses: mpsc::Sender<Pause>,
        stop: &CancellationToken,
    ) {
        while let Some(mut stream) = transitions.recv().await {
            let fds = [
                self.dns.as_raw_fd(),
                self.http.as_raw_fd(),
                self.https.as_raw_fd(),
            ];
            let offer = async {
                let (ready, quiesced) = oneshot::channel();
                let (_resume, resume) = oneshot::channel();
                pauses
                    .send(Pause { ready, resume })
                    .await
                    .map_err(io::Error::other)?;
                quiesced.await.map_err(io::Error::other)?;
                stream
                    .async_io(Interest::WRITABLE, || {
                        rights::send(stream.as_raw_fd(), &fds)
                    })
                    .await?;
                if stream.read_u8().await? != rights::ADOPTED {
                    return Err(rights::invalid("listener handoff was not acknowledged"));
                }
                stop.cancel();
                Ok(())
            };
            match timeout(HANDOFF_TIMEOUT, offer).await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => tracing::debug!(%error, "gateway listener handoff declined"),
                Err(error) => tracing::debug!(%error, "gateway listener handoff timed out"),
            }
        }
        // A closed control channel cannot commit a handoff.
        std::future::pending().await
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
    let mut backoff = ReceiveBackoff::default();
    loop {
        match receive().await {
            Ok(value) => return value,
            Err(error) => backoff.failed(service, &error).await,
        }
    }
}

#[derive(Default)]
pub(crate) struct ReceiveBackoff {
    delay: Option<Duration>,
}

impl ReceiveBackoff {
    pub(crate) async fn failed(&mut self, service: &str, error: &io::Error) {
        let delay = *self.delay.get_or_insert_with(|| {
            tracing::warn!(service, %error, "gateway listener receive failed");
            RECEIVE_RETRY
        });
        sleep(delay).await;
        self.delay = Some((delay * 2).min(MAX_RECEIVE_RETRY));
    }

    pub(crate) fn reset(&mut self) {
        self.delay = None;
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
    lock: Option<Arc<File>>,
}

impl Scope {
    fn new(lock: Option<Arc<File>>) -> Self {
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
        let start = tokio::time::Instant::now();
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
        assert_eq!(start.elapsed(), RECEIVE_RETRY * 3);
    }
}
