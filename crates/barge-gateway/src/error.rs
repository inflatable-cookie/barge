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
    /// A transactional listener handoff failed.
    #[error(transparent)]
    Handoff(#[from] HandoffError),
    /// The peer sent an invalid frame or response.
    #[error("gateway protocol: {0}")]
    Protocol(String),
    /// The host could not complete the requested operation.
    #[error("gateway host: {0}")]
    Remote(String),
}

/// Failure during a transactional listener handoff between gateway hosts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HandoffError {
    /// The live donor changed between the pre-check and the handoff handshake.
    #[error(
        "gateway donor changed during replacement: expected {expected}, the live donor is {}",
        actual.as_deref().unwrap_or("(unknown)")
    )]
    DonorChanged {
        expected: String,
        actual: Option<String>,
    },
    /// A protocol-compatible donor declined replacement at the handshake.
    #[error(
        "gateway host version {host_version} refused listener handoff; check protocol and state directory"
    )]
    Refused { host_version: u32 },
    /// The donor closed the handoff stream before completing its offer.
    #[error("listener handoff ended before the donor completed its offer")]
    Aborted,
    /// The successor did not acknowledge adopting the offered listeners.
    #[error("listener handoff was not acknowledged")]
    NotAcknowledged,
    /// The donor did not commit the handoff after the successor acknowledged adoption.
    #[error("listener handoff was not committed")]
    NotCommitted,
    /// The donor's handoff offer contained invalid, mismatched, or duplicate descriptors.
    #[error("invalid listener handoff offer: {0}")]
    InvalidOffer(String),
}

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Invalid(message.into())
}
