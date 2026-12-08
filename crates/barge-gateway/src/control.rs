use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, Instant};
use tokio_util::sync::CancellationToken;

use crate::private_state::{check_dir, check_peer, check_socket, parent};
use crate::{Error, Owner, Route, RouteEntry, Status};

/// Version of the local control protocol. Ordinary clients require an exact match.
pub const PROTOCOL_VERSION: u32 = 4;
pub(crate) const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_REQUEST: usize = 64 * 1024;
const HELLO_SIZE: usize = 1024;
const KEEPALIVE_CHECK: Duration = Duration::from_secs(30);
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Hello {
    pub(crate) version: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) replace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) state: Option<(u64, u64)>,
    /// Host label of the replier. Successors compare it against the donor
    /// identity from their pre-check so a changed donor refuses the handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) identity: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Request {
    Register {
        route: Box<Route>,
    },
    Unregister {
        name: String,
        owner: Owner,
    },
    Renew {
        name: String,
        owner: Owner,
        lease: Duration,
    },
    List,
    Status,
    Stop {
        identity: String,
    },
    Ping,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub(crate) enum Reply {
    Route(RouteEntry),
    Removed(bool),
    Routes(Vec<RouteEntry>),
    Status(Status),
    Stopping,
    Pong,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Rejection {
    Invalid { message: String },
    Conflict { name: String, reason: String },
    NotFound { name: String },
    Certificate { name: String, reason: String },
    Failed { message: String },
}

impl From<Error> for Rejection {
    fn from(error: Error) -> Self {
        match error {
            Error::Invalid(message) => Self::Invalid { message },
            Error::Conflict { name, reason } => Self::Conflict { name, reason },
            Error::NotFound(name) => Self::NotFound { name },
            Error::Certificate { name, reason } => Self::Certificate { name, reason },
            other => Self::Failed {
                message: other.to_string(),
            },
        }
    }
}

impl From<Rejection> for Error {
    fn from(error: Rejection) -> Self {
        match error {
            Rejection::Invalid { message } => Self::Invalid(message),
            Rejection::Conflict { name, reason } => Self::Conflict { name, reason },
            Rejection::NotFound { name } => Self::NotFound(name),
            Rejection::Certificate { name, reason } => Self::Certificate { name, reason },
            Rejection::Failed { message } => Self::Remote(message),
        }
    }
}

type Response = Result<Reply, Rejection>;

pub(crate) struct Message {
    pub(crate) request: Request,
    pub(crate) reply: oneshot::Sender<Response>,
}

/// Connected control-plane client. A client sends one operation at a time.
/// Idle connections are checked and reconnected before sending an operation.
#[derive(Debug)]
pub struct Client {
    socket: PathBuf,
    version: u32,
    stream: Option<(UnixStream, Instant)>,
}

/// A version-tolerant view of the answering host.
#[derive(Clone, Debug)]
pub struct Probe {
    /// Host label from its handshake reply, when the host reports one.
    pub identity: Option<String>,
    /// Host control protocol version.
    pub version: u32,
}

impl Client {
    /// Read the answering host's identity and protocol version without
    /// requiring a version match. A replacing contender uses this to name an
    /// older donor it cannot displace yet instead of reporting `(unknown)`.
    pub async fn probe(socket: impl AsRef<Path>) -> Result<Probe, Error> {
        let (_, host) = handshake(
            socket.as_ref(),
            Hello {
                version: PROTOCOL_VERSION,
                replace: false,
                state: None,
                identity: None,
            },
        )
        .await?;
        Ok(Probe {
            identity: host.identity,
            version: host.version,
        })
    }

    /// Connect to the host at `socket` and verify its UID and protocol version.
    pub async fn connect(socket: impl AsRef<Path>) -> Result<Self, Error> {
        Self::connect_version(socket.as_ref(), PROTOCOL_VERSION).await
    }

    async fn connect_version(socket: &Path, version: u32) -> Result<Self, Error> {
        let (stream, host) = handshake(
            socket,
            Hello {
                version,
                replace: false,
                state: None,
                identity: None,
            },
        )
        .await?;
        if host.version != version {
            return Err(Error::Incompatible {
                client: version,
                host: host.version,
            });
        }
        Ok(Self {
            socket: socket.to_owned(),
            version,
            stream: Some((stream, Instant::now())),
        })
    }

    /// Claim a name or replace a registration. Returns the published route.
    pub async fn register(&mut self, route: Route) -> Result<RouteEntry, Error> {
        match self
            .call(Request::Register {
                route: Box::new(route),
            })
            .await?
        {
            Reply::Route(entry) => Ok(entry),
            _ => Err(unexpected()),
        }
    }

    /// Remove the caller's route. Returns false if the name is already absent.
    pub async fn unregister(&mut self, name: &str, owner: &Owner) -> Result<bool, Error> {
        match self
            .call(Request::Unregister {
                name: name.to_owned(),
                owner: owner.clone(),
            })
            .await?
        {
            Reply::Removed(removed) => Ok(removed),
            _ => Err(unexpected()),
        }
    }

    /// Set a new lease deadline on an active route owned by the caller.
    pub async fn renew(
        &mut self,
        name: &str,
        owner: &Owner,
        lease: Duration,
    ) -> Result<RouteEntry, Error> {
        match self
            .call(Request::Renew {
                name: name.to_owned(),
                owner: owner.clone(),
                lease,
            })
            .await?
        {
            Reply::Route(entry) => Ok(entry),
            _ => Err(unexpected()),
        }
    }

    /// List current routes in name order.
    pub async fn list(&mut self) -> Result<Vec<RouteEntry>, Error> {
        match self.call(Request::List).await? {
            Reply::Routes(routes) => Ok(routes),
            _ => Err(unexpected()),
        }
    }

    /// Read the host's identity, endpoints and statistics.
    pub async fn status(&mut self) -> Result<Status, Error> {
        match self.call(Request::Status).await? {
            Reply::Status(status) => Ok(status),
            _ => Err(unexpected()),
        }
    }

    /// Request graceful shutdown of an opted-in host with the named identity.
    /// The identity check and acceptance happen on the same connection.
    pub async fn stop(&mut self, identity: &str) -> Result<(), Error> {
        match self
            .call(Request::Stop {
                identity: identity.to_owned(),
            })
            .await?
        {
            Reply::Stopping => Ok(()),
            _ => Err(unexpected()),
        }
    }

    async fn call(&mut self, request: Request) -> Result<Reply, Error> {
        // If this operation is cancelled with a partial frame in flight, the
        // stream is dropped. A later call cannot mistake its reply for another.
        let stream = match self.stream.take() {
            Some((mut stream, last_call)) => match check_connection(&mut stream, last_call).await {
                Ok(()) => Some(stream),
                Err(Error::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    None
                }
                Err(error) => return Err(error),
            },
            None => None,
        };
        let mut stream = match stream {
            Some(stream) => stream,
            None => {
                let mut client = Self::connect_version(&self.socket, self.version).await?;
                client.stream.take().ok_or_else(disconnected)?.0
            }
        };
        // An operation whose reply is lost may already have committed.
        let response = exchange(&mut stream, &request).await?;
        self.stream = Some((stream, Instant::now()));
        response.map_err(Error::from)
    }
}

async fn check_connection(stream: &mut UnixStream, last_call: Instant) -> Result<(), Error> {
    match stream.try_read(&mut [0]) {
        Ok(0) => return Err(disconnected()),
        Ok(_) => return Err(unexpected()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error.into()),
    }
    if last_call.elapsed() >= KEEPALIVE_CHECK {
        match exchange(stream, &Request::Ping).await? {
            Ok(Reply::Pong) => {}
            Ok(_) => return Err(unexpected()),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn exchange(stream: &mut UnixStream, request: &Request) -> Result<Response, Error> {
    deadline(async {
        send(stream, request, MAX_REQUEST).await?;
        receive(stream, MAX_FRAME).await?.ok_or_else(disconnected)
    })
    .await?
}

pub(crate) async fn handshake(socket: &Path, hello: Hello) -> Result<(UnixStream, Hello), Error> {
    check_dir(parent(socket)?)?;
    check_socket(socket)?;
    let mut stream = deadline(UnixStream::connect(socket)).await??;
    check_peer(&stream)?;
    let server = deadline(async {
        send(&mut stream, &hello, HELLO_SIZE).await?;
        receive(&mut stream, HELLO_SIZE)
            .await?
            .ok_or_else(disconnected)
    })
    .await??;
    Ok((stream, server))
}

pub(crate) async fn serve_peer(
    mut stream: UnixStream,
    requests: mpsc::Sender<Message>,
    handoff: mpsc::Sender<UnixStream>,
    state: (u64, u64),
    identity: &str,
    stop: CancellationToken,
) -> Result<(), Error> {
    check_peer(&stream)?;
    let Some(hello) = deadline(receive::<Hello>(&mut stream, HELLO_SIZE)).await?? else {
        return Ok(());
    };
    let replace = hello.replace && hello.version >= PROTOCOL_VERSION && hello.state == Some(state);
    deadline(send(
        &mut stream,
        &Hello {
            version: PROTOCOL_VERSION,
            replace,
            state: None,
            identity: Some(identity.to_owned()),
        },
        HELLO_SIZE,
    ))
    .await??;
    if replace {
        return handoff
            .try_send(stream)
            .map_err(|_| Error::Protocol("another gateway transition is pending".to_owned()));
    }
    if hello.version != PROTOCOL_VERSION || hello.replace {
        return Ok(());
    }
    while let Some(request) = deadline(receive(&mut stream, MAX_REQUEST)).await?? {
        if matches!(request, Request::Ping) {
            let pong: Response = Ok(Reply::Pong);
            deadline(send(&mut stream, &pong, MAX_FRAME)).await??;
            continue;
        }
        let (reply, response) = oneshot::channel();
        let stopping = deadline(async {
            requests
                .send(Message { request, reply })
                .await
                .map_err(|_| disconnected())?;
            let response = response.await.map_err(|_| disconnected())?;
            let stopping = matches!(&response, Ok(Reply::Stopping));
            send(&mut stream, &response, MAX_FRAME).await?;
            Ok::<_, Error>(stopping)
        })
        .await??;
        if stopping {
            stop.cancel();
            return Ok(());
        }
    }
    Ok(())
}

fn unexpected() -> Error {
    Error::Protocol("unexpected reply type".to_owned())
}

fn disconnected() -> Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "gateway control connection closed",
    )
    .into()
}

async fn deadline<T>(future: impl std::future::Future<Output = T>) -> Result<T, Error> {
    timeout(EXCHANGE_TIMEOUT, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "gateway control exchange timed out",
        )
        .into()
    })
}

pub(crate) async fn send<T: Serialize>(
    stream: &mut UnixStream,
    value: &T,
    limit: usize,
) -> Result<(), Error> {
    let bytes = serde_json::to_vec(value).map_err(|error| Error::Protocol(error.to_string()))?;
    if bytes.len() > limit {
        return Err(Error::Protocol(
            "control frame exceeds the size limit".to_owned(),
        ));
    }
    let len = u32::try_from(bytes.len()).map_err(|error| Error::Protocol(error.to_string()))?;
    stream.write_u32(len).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub(crate) async fn receive<T: DeserializeOwned>(
    stream: &mut UnixStream,
    limit: usize,
) -> Result<Option<T>, Error> {
    let mut size = [0u8; 4];
    if stream.read(&mut size[..1]).await? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut size[1..]).await?;
    let size = u32::from_be_bytes(size) as usize;
    if size == 0 || size > limit {
        return Err(Error::Protocol("invalid control frame length".to_owned()));
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| Error::Protocol(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_control_frame_expires_after_handshake() {
        let (server, mut peer) = UnixStream::pair().unwrap();
        let (requests, _incoming) = mpsc::channel(1);
        let (handoff, _transitions) = mpsc::channel(1);
        let peer_io = async {
            let hello = Hello {
                version: PROTOCOL_VERSION,
                replace: false,
                state: None,
                identity: None,
            };
            send(&mut peer, &hello, HELLO_SIZE).await.unwrap();
            assert_eq!(
                receive::<Hello>(&mut peer, HELLO_SIZE)
                    .await
                    .unwrap()
                    .unwrap()
                    .version,
                PROTOCOL_VERSION
            );
            peer.write_u8(0).await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        };
        let (result, ()) = tokio::join!(
            serve_peer(
                server,
                requests,
                handoff,
                (0, 0),
                "test",
                CancellationToken::new()
            ),
            peer_io
        );
        assert!(matches!(result, Err(Error::Io(error)) if error.kind() == io::ErrorKind::TimedOut));
    }
}
