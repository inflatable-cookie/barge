use std::collections::BTreeSet;
use std::fs::{self, File};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
    adopt_lock, atomic_write, bind_control, check_dir, parent, private_dir, try_lock, RemoveOnDrop,
};
use crate::proxy;
use crate::registration::{Pause, Registry, Shared};
use crate::tcp_alias::{Aliases, Key};
use crate::{Client, Config, Endpoints, Error, HandoffError, PROTOCOL_VERSION};

const ELECTION_TIMEOUT: Duration = Duration::from_secs(15);
const ELECTION_RETRY: Duration = Duration::from_millis(25);
const RECEIVE_RETRY: Duration = Duration::from_millis(100);
const MAX_RECEIVE_RETRY: Duration = Duration::from_secs(5);
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const HANDOFF_DRAIN: Duration = Duration::from_secs(30);
const TRANSACTIONAL_HANDOFF_VERSION: u32 = 4;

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
    elect_host(&mut config, false, None).await
}

/// Take over a running host's listeners or bind new ones if it has stopped.
/// The running host must support transactional handoff and use an equal or
/// older protocol. When the caller observed a donor in a status pre-check,
/// `donor` names that host identity and the handoff is refused if the live
/// donor differs, so a host started after the pre-check cannot be displaced.
pub async fn elect_replacing(mut config: Config, donor: Option<&str>) -> Result<Election, Error> {
    elect_host(&mut config, true, donor).await
}

async fn elect_host(
    config: &mut Config,
    replace: bool,
    donor: Option<&str>,
) -> Result<Election, Error> {
    config.validate()?;
    private_dir(parent(&config.paths.lock)?)?;
    private_dir(parent(&config.paths.control)?)?;
    let deadline = tokio::time::Instant::now() + ELECTION_TIMEOUT;
    let _transition =
        election_deadline(deadline, wait_for_lock(&config.paths.transition_lock())).await?;
    match election_deadline(deadline, contend(config, replace, donor)).await? {
        Contender::Cold(lock) => Ok(Election::Host(Box::new(Host::bind(config, lock).await?))),
        Contender::Handoff(offer) => Ok(Election::Host(Box::new(
            offer.adopt(config, deadline).await?,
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
    Cold(File),
    Handoff(Offer),
    Client(Client),
}

async fn contend(config: &Config, replace: bool, donor: Option<&str>) -> Result<Contender, Error> {
    loop {
        if let Some(lock) = try_lock(&config.paths.lock)? {
            return Ok(Contender::Cold(lock));
        }
        let result = if replace {
            request_handoff(config, donor).await.map(Ok)
        } else {
            Client::connect(&config.paths.control).await.map(Err)
        };
        match result {
            Ok(Ok(offer)) => return Ok(Contender::Handoff(offer)),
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

struct Offer {
    lock: File,
    listeners: Listeners,
    aliases: Aliases,
    stream: UnixStream,
}

impl Offer {
    async fn adopt(self, config: &Config, deadline: tokio::time::Instant) -> Result<Host, Error> {
        let Self {
            lock,
            listeners,
            aliases,
            mut stream,
        } = self;
        // Any preparation error drops only the duplicates and tells the donor
        // to resume mutations by closing the offer stream without acknowledging.
        let mut host = election_deadline(
            deadline,
            Host::prepare(config, lock, listeners, Some(aliases)),
        )
        .await?;
        write_adopted(&mut stream).await?;
        read_committed(&mut stream).await?;
        // EOF after COMMITTED means the donor has stopped its registry and
        // accept loops. The shared flock has remained held the entire time.
        host.socket_cleanup = RemoveOnDrop::new(config.paths.control.clone());
        host.snapshot_cleanup = RemoveOnDrop::new(config.paths.snapshot());
        Ok(host)
    }
}

async fn request_handoff(config: &Config, donor: Option<&str>) -> Result<Offer, Error> {
    check_dir(&config.paths.state)?;
    let state = state_identity(&config.paths.state)?;
    let (mut stream, host) = control::handshake(
        &config.paths.control,
        control::Hello {
            version: PROTOCOL_VERSION,
            replace: true,
            state: Some(state),
            identity: None,
        },
    )
    .await?;
    if let Some(expected) = donor {
        if host.identity.as_deref() != Some(expected) {
            return Err(HandoffError::DonorChanged {
                expected: expected.to_owned(),
                actual: host.identity,
            }
            .into());
        }
    }
    if !(TRANSACTIONAL_HANDOFF_VERSION..=PROTOCOL_VERSION).contains(&host.version) {
        return Err(Error::Incompatible {
            client: PROTOCOL_VERSION,
            host: host.version,
        });
    }
    if !host.replace {
        return Err(HandoffError::Refused {
            host_version: host.version,
        }
        .into());
    }
    let keys = receive_handoff_keys(&mut stream).await?;
    let [lock, control_socket, dns, http, https] = receive_handoff_fds(&stream).await?;
    let lock = adopt_lock(File::from(lock), &config.paths.lock)?;
    let control = UnixListener::from_std(
        rights::control(control_socket, &config.paths.control).map_err(offer_io_error)?,
    )?;
    let dns = UdpSocket::from_std(rights::udp(dns, config.dns_bind).map_err(offer_io_error)?)?;
    let http = TcpListener::from_std(rights::tcp(http, config.http_bind).map_err(offer_io_error)?)?;
    let https =
        TcpListener::from_std(rights::tcp(https, config.https_bind).map_err(offer_io_error)?)?;
    let mut addresses = BTreeSet::from([http.local_addr()?, https.local_addr()?]);
    if addresses.len() != 2 {
        return Err(HandoffError::InvalidOffer(
            "handoff returned the same TCP endpoint twice".to_owned(),
        )
        .into());
    }
    let mut aliases = Aliases::default();
    for key in keys {
        let [fd] = receive_handoff_fds(&stream).await?;
        let socket =
            TcpListener::from_std(rights::tcp(fd, key.address().into()).map_err(offer_io_error)?)?;
        if !addresses.insert(socket.local_addr()?) {
            return Err(HandoffError::InvalidOffer(
                "handoff returned a duplicate TCP endpoint".to_owned(),
            )
            .into());
        }
        aliases.adopt(key, socket)?;
    }
    Ok(Offer {
        lock,
        listeners: Listeners {
            data: DataListeners { dns, http, https },
            control,
        },
        aliases,
        stream,
    })
}

async fn write_adopted(stream: &mut UnixStream) -> Result<(), Error> {
    stream.write_u8(rights::ADOPTED).await.map_err(|error| {
        if is_disconnect(&error) {
            HandoffError::NotCommitted.into()
        } else {
            Error::Io(error)
        }
    })
}

async fn read_committed(stream: &mut UnixStream) -> Result<(), Error> {
    let committed = match stream.read_u8().await {
        Ok(byte) => byte == rights::COMMITTED,
        Err(error) if is_disconnect(&error) => false,
        Err(error) => return Err(error.into()),
    };
    let eof = if committed {
        match stream.read(&mut [0]).await {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) if is_disconnect(&error) => false,
            Err(error) => return Err(error.into()),
        }
    } else {
        false
    };
    if !committed || !eof {
        return Err(HandoffError::NotCommitted.into());
    }
    Ok(())
}

async fn read_adopted(stream: &mut UnixStream) -> Result<(), Error> {
    match stream.read_u8().await {
        Ok(byte) if byte == rights::ADOPTED => Ok(()),
        Ok(_) => Err(HandoffError::NotAcknowledged.into()),
        Err(error) if is_disconnect(&error) => Err(HandoffError::NotAcknowledged.into()),
        Err(error) => Err(error.into()),
    }
}

async fn receive_handoff_keys(stream: &mut UnixStream) -> Result<Vec<Key>, Error> {
    match control::receive::<Vec<Key>>(stream, control::MAX_FRAME).await {
        Ok(Some(keys)) => Ok(keys),
        Ok(None) => Err(HandoffError::Aborted.into()),
        Err(Error::Io(error)) if is_disconnect(&error) => Err(HandoffError::Aborted.into()),
        Err(Error::Protocol(message)) => Err(HandoffError::InvalidOffer(message).into()),
        Err(error) => Err(error),
    }
}

async fn receive_handoff_fds<const N: usize>(
    stream: &UnixStream,
) -> Result<[std::os::fd::OwnedFd; N], Error> {
    rights::receive_ready(stream).await.map_err(|error| {
        if is_disconnect(&error) {
            HandoffError::Aborted.into()
        } else {
            offer_io_error(error)
        }
    })
}

fn offer_io_error(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::InvalidData {
        HandoffError::InvalidOffer(error.to_string()).into()
    } else {
        Error::Io(error)
    }
}

fn is_disconnect(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    )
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
    tls: TlsAcceptor,
    socket_cleanup: RemoveOnDrop,
    snapshot_cleanup: RemoveOnDrop,
    // Keep the lock through filesystem cleanup, even before serve starts.
    lock: Arc<File>,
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
    async fn bind(config: &Config, lock: File) -> Result<Self, Error> {
        private_dir(&config.paths.state)?;
        let (control, socket_cleanup) = bind_control(&config.paths.control).await?;
        let snapshot = config.paths.snapshot();
        match fs::remove_file(&snapshot) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let snapshot_cleanup = RemoveOnDrop::new(snapshot);
        let data = DataListeners::bind(config).await?;
        let mut host = Self::prepare(config, lock, Listeners { data, control }, None).await?;
        host.socket_cleanup = socket_cleanup;
        host.snapshot_cleanup = snapshot_cleanup;
        Ok(host)
    }

    async fn prepare(
        config: &Config,
        lock: File,
        listeners: Listeners,
        aliases: Option<Aliases>,
    ) -> Result<Self, Error> {
        let lock = Arc::new(lock);
        let state = state_identity(&config.paths.state)?;
        let endpoints = Endpoints {
            dns: listeners.data.dns.local_addr()?,
            http: listeners.data.http.local_addr()?,
            https: listeners.data.https.local_addr()?,
            control: config.paths.control.clone(),
        };

        let scope = Scope::new(Some(lock.clone()));
        let cancel = scope.cancel.clone().drop_guard();
        let data_scope = Scope::new(None);
        let data_cancel = Some(data_scope.cancel.clone().drop_guard());
        let shared = Arc::new(Shared::new(config, endpoints));
        let registry = Registry::open(
            config,
            shared.clone(),
            scope.clone(),
            data_scope.clone(),
            aliases,
        )
        .await?;
        let tls = crate::tls::acceptor(shared.clone())?;
        let encoded =
            serde_json::to_vec(shared.endpoints()).map_err(|error| invalid(error.to_string()))?;
        atomic_write(&config.paths.snapshot(), &encoded)??;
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
            listeners,
            tls,
            socket_cleanup: RemoveOnDrop::default(),
            snapshot_cleanup: RemoveOnDrop::default(),
            lock,
        })
    }

    /// Bound endpoints, available before entering the host loop.
    pub fn endpoints(&self) -> &Endpoints {
        self.shared.endpoints()
    }

    /// Serve until shutdown, idle expiry, or a successful listener handoff.
    /// On handoff, allow accepted HTTP(S) and TCP alias connections to drain
    /// for up to 30 seconds.
    pub async fn serve(mut self, shutdown: impl Future<Output = ()>) {
        let data = self.data_scope.clone();
        let _cancel_data = self.data_cancel.take();
        let committed = self.run(shutdown, &data).await;
        if committed.is_some() {
            self.socket_cleanup.disarm();
            self.snapshot_cleanup.disarm();
        }
        self.scope.cancel.cancel();
        self.scope.tasks.close();
        self.scope.tasks.wait().await;
        // Stop accepts and release the donor's state before signaling EOF.
        // Accepted connections keep their independent draining scope.
        drop(self);
        let handed_off = committed.is_some();
        drop(committed);
        if handed_off {
            data.tasks.close();
            let _ = timeout(HANDOFF_DRAIN, data.tasks.wait()).await;
        }
        data.cancel.cancel();
        data.tasks.close();
        data.tasks.wait().await;
    }

    async fn run(
        &mut self,
        shutdown: impl Future<Output = ()>,
        data: &Scope,
    ) -> Option<UnixStream> {
        let (requests, incoming) = mpsc::channel(32);
        let (handoff, mut transitions) = mpsc::channel(1);
        let stop = CancellationToken::new();
        let (pause, pauses) = mpsc::channel(1);
        let registry = self.registry.run(incoming, pauses, &stop, self.idle_grace);
        let listeners = async {
            let committed = tokio::select! {
                _ = shutdown => None,
                _ = stop.cancelled() => None,
                () = self.listeners.data.serve(&self.local_tlds, &self.shared, data, &self.tls) => None,
                () = self.listeners.serve_control(&self.scope, requests, handoff, self.state, self.shared.identity(), &stop) => None,
                stream = self.listeners.transfer(&self.lock, &mut transitions, pause) => Some(stream),
            };
            stop.cancel();
            committed
        };
        let (handed_off, ()) = tokio::join!(listeners, registry);
        handed_off
    }
}

struct Listeners {
    data: DataListeners,
    control: UnixListener,
}

impl Listeners {
    async fn serve_control(
        &self,
        scope: &Scope,
        requests: mpsc::Sender<control::Message>,
        handoff: mpsc::Sender<UnixStream>,
        state: (u64, u64),
        identity: &str,
        stop: &CancellationToken,
    ) {
        let control_slots = Arc::new(tokio::sync::Semaphore::new(128));
        loop {
            let (stream, _) = receive_with_retry("control", || self.control.accept()).await;
            if let Ok(slot) = control_slots.clone().try_acquire_owned() {
                let sender = requests.clone();
                let handoff = handoff.clone();
                let identity = identity.to_owned();
                let stop = stop.clone();
                scope.spawn(async move {
                    let _slot = slot;
                    if let Err(error) =
                        control::serve_peer(stream, sender, handoff, state, &identity, stop).await
                    {
                        tracing::debug!(%error, "gateway control peer disconnected");
                    }
                });
            }
        }
    }

    async fn transfer(
        &self,
        lock: &File,
        transitions: &mut mpsc::Receiver<UnixStream>,
        pauses: mpsc::Sender<Pause>,
    ) -> UnixStream {
        while let Some(mut stream) = transitions.recv().await {
            let fds = [
                lock.as_raw_fd(),
                self.control.as_raw_fd(),
                self.data.dns.as_raw_fd(),
                self.data.http.as_raw_fd(),
                self.data.https.as_raw_fd(),
            ];
            let offer = async {
                let (ready, quiesced) = oneshot::channel();
                let (_resume, resume) = oneshot::channel();
                pauses
                    .send(Pause { ready, resume })
                    .await
                    .map_err(io::Error::other)?;
                let aliases = quiesced.await.map_err(io::Error::other)?;
                let keys = aliases.iter().map(|(key, _)| key).collect::<Vec<_>>();
                control::send(&mut stream, &keys, control::MAX_FRAME).await?;
                rights::send_ready(&stream, &fds).await?;
                for (_, socket) in aliases {
                    rights::send_ready(&stream, &[socket.as_raw_fd()]).await?;
                }
                read_adopted(&mut stream).await?;
                stream.write_u8(rights::COMMITTED).await?;
                Ok::<_, Error>(())
            };
            match timeout(HANDOFF_TIMEOUT, offer).await {
                Ok(Ok(())) => return stream,
                Ok(Err(error)) => tracing::debug!(%error, "gateway listener handoff declined"),
                Err(error) => tracing::debug!(%error, "gateway listener handoff timed out"),
            }
        }
        // A closed control channel cannot commit a handoff.
        std::future::pending().await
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

    #[tokio::test]
    async fn handoff_ack_and_commit_failures_return_typed_errors() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        sender.write_u8(b'X').await.unwrap();
        assert!(matches!(
            read_adopted(&mut receiver).await,
            Err(Error::Handoff(HandoffError::NotAcknowledged))
        ));

        let (sender, mut receiver) = UnixStream::pair().unwrap();
        drop(sender);
        assert!(matches!(
            read_adopted(&mut receiver).await,
            Err(Error::Handoff(HandoffError::NotAcknowledged))
        ));

        let (mut donor, mut successor) = UnixStream::pair().unwrap();
        donor.write_u8(b'X').await.unwrap();
        assert!(matches!(
            read_committed(&mut successor).await,
            Err(Error::Handoff(HandoffError::NotCommitted))
        ));

        let (mut donor, mut successor) = UnixStream::pair().unwrap();
        donor.write_all(&[rights::COMMITTED, b'!']).await.unwrap();
        assert!(matches!(
            read_committed(&mut successor).await,
            Err(Error::Handoff(HandoffError::NotCommitted))
        ));

        let (donor, mut successor) = UnixStream::pair().unwrap();
        drop(donor);
        assert!(matches!(
            read_committed(&mut successor).await,
            Err(Error::Handoff(HandoffError::NotCommitted))
        ));
    }

    #[tokio::test]
    async fn request_handoff_classifies_aborted_refused_and_invalid_offers() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

        let temp = tempfile::Builder::new()
            .prefix("gw-handoff-")
            .tempdir_in("/tmp")
            .unwrap();
        let config = Config::private(temp.path().join("state"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&config.paths.state)
            .unwrap();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&config.paths.lock)
            .unwrap();
        let control = tokio::net::UnixListener::bind(&config.paths.control).unwrap();
        std::fs::set_permissions(
            &config.paths.control,
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();

        let dns = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control_std =
            std::os::unix::net::UnixListener::bind(temp.path().join("other.sock")).unwrap();
        let bad_lock = tempfile::NamedTempFile::new_in(temp.path()).unwrap();

        let server = tokio::spawn(async move {
            // Case 1: Refused
            let (mut s, _) = control.accept().await.unwrap();
            let _ = control::receive::<control::Hello>(&mut s, 1024)
                .await
                .unwrap();
            control::send(
                &mut s,
                &control::Hello {
                    version: PROTOCOL_VERSION,
                    replace: false,
                    state: None,
                    identity: Some("donor".to_owned()),
                },
                1024,
            )
            .await
            .unwrap();
            drop(s);

            // Case 2: Aborted before alias list
            let (mut s, _) = control.accept().await.unwrap();
            let _ = control::receive::<control::Hello>(&mut s, 1024)
                .await
                .unwrap();
            control::send(
                &mut s,
                &control::Hello {
                    version: PROTOCOL_VERSION,
                    replace: true,
                    state: None,
                    identity: Some("donor".to_owned()),
                },
                1024,
            )
            .await
            .unwrap();
            drop(s);

            // Case 3: Aborted mid-FD transfer
            let (mut s, _) = control.accept().await.unwrap();
            let _ = control::receive::<control::Hello>(&mut s, 1024)
                .await
                .unwrap();
            control::send(
                &mut s,
                &control::Hello {
                    version: PROTOCOL_VERSION,
                    replace: true,
                    state: None,
                    identity: Some("donor".to_owned()),
                },
                1024,
            )
            .await
            .unwrap();
            control::send(&mut s, &Vec::<Key>::new(), 1024)
                .await
                .unwrap();
            drop(s);

            // Case 4: InvalidOffer (mismatched lock file)
            let (mut s, _) = control.accept().await.unwrap();
            let _ = control::receive::<control::Hello>(&mut s, 1024)
                .await
                .unwrap();
            control::send(
                &mut s,
                &control::Hello {
                    version: PROTOCOL_VERSION,
                    replace: true,
                    state: None,
                    identity: Some("donor".to_owned()),
                },
                1024,
            )
            .await
            .unwrap();
            control::send(&mut s, &Vec::<Key>::new(), 1024)
                .await
                .unwrap();
            rights::send_ready(
                &s,
                &[
                    bad_lock.as_file().as_raw_fd(),
                    control_std.as_raw_fd(),
                    dns.as_raw_fd(),
                    http.as_raw_fd(),
                    http.as_raw_fd(),
                ],
            )
            .await
            .unwrap();
            drop(s);

            // Case 5: InvalidOffer (duplicate HTTP/HTTPS endpoint)
            let (mut s, _) = control.accept().await.unwrap();
            let _ = control::receive::<control::Hello>(&mut s, 1024)
                .await
                .unwrap();
            control::send(
                &mut s,
                &control::Hello {
                    version: PROTOCOL_VERSION,
                    replace: true,
                    state: None,
                    identity: Some("donor".to_owned()),
                },
                1024,
            )
            .await
            .unwrap();
            control::send(&mut s, &Vec::<Key>::new(), 1024)
                .await
                .unwrap();
            rights::send_ready(
                &s,
                &[
                    lock.as_raw_fd(),
                    control.as_raw_fd(),
                    dns.as_raw_fd(),
                    http.as_raw_fd(),
                    http.as_raw_fd(),
                ],
            )
            .await
            .unwrap();
        });

        assert!(matches!(
            request_handoff(&config, None).await,
            Err(Error::Handoff(HandoffError::Refused {
                host_version: PROTOCOL_VERSION
            }))
        ));
        assert!(matches!(
            request_handoff(&config, None).await,
            Err(Error::Handoff(HandoffError::Aborted))
        ));
        assert!(matches!(
            request_handoff(&config, None).await,
            Err(Error::Handoff(HandoffError::Aborted))
        ));
        assert!(matches!(
            request_handoff(&config, None).await,
            Err(Error::Handoff(HandoffError::InvalidOffer(_)))
        ));
        assert!(matches!(
            request_handoff(&config, None).await,
            Err(Error::Handoff(HandoffError::InvalidOffer(_)))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn real_donor_survives_unacknowledged_handoff_and_accepts_replacement() {
        let temp = tempfile::Builder::new()
            .prefix("gw-unack-")
            .tempdir_in("/tmp")
            .unwrap();
        let mut donor_config = Config::private(temp.path().join("state"));
        donor_config.identity = "effigy".to_owned();
        donor_config.control_shutdown = true;
        let Election::Host(donor) = elect(donor_config.clone()).await.unwrap() else {
            panic!("donor must elect");
        };
        let paths = donor_config.paths.clone();
        let donor_task = tokio::spawn(donor.serve(std::future::pending()));

        // Send a bad acknowledgement byte on the first handoff attempt so the
        // donor hits HandoffError::NotAcknowledged and keeps serving.
        let state = state_identity(&paths.state).unwrap();
        let (mut stream, hello) = control::handshake(
            &paths.control,
            control::Hello {
                version: PROTOCOL_VERSION,
                replace: true,
                state: Some(state),
                identity: None,
            },
        )
        .await
        .unwrap();
        assert!(hello.replace);
        let _keys = control::receive::<Vec<Key>>(&mut stream, control::MAX_FRAME)
            .await
            .unwrap()
            .unwrap();
        let fds = rights::receive_ready::<5>(&stream).await.unwrap();
        drop(fds);
        stream.write_u8(b'X').await.unwrap();
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        drop(stream);

        // The donor still serves and hands off cleanly to the real successor.
        let mut successor_config = Config::private(paths.state.clone());
        successor_config.identity = "barge".to_owned();
        successor_config.control_shutdown = true;
        let Election::Host(successor) = elect_replacing(successor_config, Some("effigy"))
            .await
            .unwrap()
        else {
            panic!("successor must elect via handoff");
        };
        let successor_task = tokio::spawn(successor.serve(std::future::pending()));
        donor_task.await.unwrap();
        let mut client = Client::connect(&paths.control).await.unwrap();
        assert_eq!(client.status().await.unwrap().identity, "barge");
        client.stop("barge").await.unwrap();
        successor_task.await.unwrap();
    }
}
