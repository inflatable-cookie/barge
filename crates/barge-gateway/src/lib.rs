//! Host and client for Barge's local DNS, HTTP, HTTPS and TCP gateway.
//!
//! Use [elect] with the same [Paths] in both tools. The winner runs
//! [Host::serve], and callers use [Client] for registration and status.
//! [Config::private] runs the same host on ephemeral loopback listeners.
//!
//! The gateway uses Unix sockets and supports macOS and Linux.

pub mod bind_broker;
mod config;
mod control;
mod dns;
mod error;
mod host;
mod listener_handoff;
#[cfg(target_os = "macos")]
mod macos_socket;
mod private_state;
mod proxy;
mod registration;
mod routes;
pub mod setup;
mod stats;
mod tcp_alias;
mod tls;

pub use config::{Clock, Config, Paths};
pub use control::{Client, Probe, PROTOCOL_VERSION};
pub use error::{Error, HandoffError};
pub use host::{elect, elect_replacing, Election, Host};
pub use routes::{Owner, Route, RouteEntry, TcpAlias};
pub use stats::{Endpoints, Stats, Status};
pub use tls::{Certificate, CertificateIssuer, Mkcert};
