use std::{io, net::SocketAddr};

/// An election, configuration, control or registration failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A runtime or filesystem operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// A listener could not open its configured address.
    #[error("cannot bind {service} at {address}: {source}")]
    Bind {
        service: &'static str,
        address: SocketAddr,
        #[source]
        source: io::Error,
    },
    /// The supplied configuration or route is invalid.
    #[error("{0}")]
    Invalid(String),
    /// An existing route is held by another owner.
    #[error("route {name} is held by another owner: {reason}")]
    Conflict { name: String, reason: String },
    /// The named route has no active claim.
    #[error("route {0} is not registered")]
    NotFound(String),
    /// A certificate could not be issued, read or validated.
    #[error("TLS certificate for {name}: {reason}")]
    Certificate { name: String, reason: String },
    /// The control client and host disagree about the protocol version.
    #[error("gateway protocol mismatch: client version {client}, host version {host}")]
    Incompatible { client: u32, host: u32 },
    /// The peer sent an invalid frame or response.
    #[error("gateway protocol: {0}")]
    Protocol(String),
    /// The host could not complete the requested operation.
    #[error("gateway host: {0}")]
    Remote(String),
}

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}
