use std::net::{IpAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hyper::http::uri::Authority;
use serde::{Deserialize, Serialize};

use crate::error::invalid;
use crate::Error;

/// Claim identity. The tool and token together identify the owner.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Owner {
    /// Tool making the claim.
    pub tool: String,
    /// Checkout or opaque service identity assigned by the tool.
    pub token: String,
    /// Optional local checkout whose deletion permits takeover.
    pub checkout: Option<PathBuf>,
}

impl Owner {
    /// Construct an owner with an opaque token.
    pub fn new(tool: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            token: token.into(),
            checkout: None,
        }
    }

    /// Record a local checkout as evidence of ownership.
    #[must_use]
    pub fn with_checkout(mut self, path: impl Into<PathBuf>) -> Self {
        self.checkout = Some(path.into());
        self
    }

    pub(crate) fn same_claim(&self, other: &Self) -> bool {
        self.tool == other.tool && self.token == other.token
    }

    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.tool.trim().is_empty() || self.token.trim().is_empty() {
            return Err(invalid("route owner tool and token cannot be empty"));
        }
        if self
            .checkout
            .as_deref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(invalid("route owner checkout must be an absolute path"));
        }
        Ok(())
    }

    pub(crate) fn checkout_path(&self) -> Option<&Path> {
        self.checkout.as_deref()
    }
}

/// Forward raw TCP from a route's loopback address.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TcpAlias {
    /// IPv4 loopback address and port. Port zero requests an ephemeral port.
    pub bind: SocketAddrV4,
    /// Destination as `host:port`, including bracketed IPv6 when needed.
    pub target: String,
}

/// A named route with an HTTP upstream, a TCP alias, or both.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Route {
    /// DNS name (case-insensitive, with no wildcard).
    pub name: String,
    /// HTTP upstream as `host:port`, including bracketed IPv6 when needed.
    /// A TCP-only route has no upstream.
    pub upstream: Option<String>,
    /// Serve HTTPS for this name and redirect plain HTTP to it.
    pub tls: bool,
    /// Optional TCP listener. Its address also becomes the DNS A answer.
    pub tcp: Option<TcpAlias>,
    /// Owner of this registration.
    pub owner: Owner,
    /// Relative lease duration, measured from successful registration or renewal.
    pub lease: Option<Duration>,
}

impl Route {
    /// Construct an HTTP route with no lease or TCP alias.
    pub fn new(name: impl Into<String>, upstream: impl Into<String>, owner: Owner) -> Self {
        Self {
            name: name.into(),
            upstream: Some(upstream.into()),
            tls: false,
            tcp: None,
            owner,
            lease: None,
        }
    }

    /// Construct a DNS and TCP route with no HTTP upstream or lease.
    pub fn tcp_only(name: impl Into<String>, tcp: TcpAlias, owner: Owner) -> Self {
        Self {
            name: name.into(),
            upstream: None,
            tls: false,
            tcp: Some(tcp),
            owner,
            lease: None,
        }
    }

    pub(crate) fn validate(&mut self, private: bool) -> Result<(), Error> {
        self.name = normalize_name(&self.name)?;
        if self.upstream.is_none() && self.tcp.is_none() {
            return Err(invalid("a route needs an HTTP upstream or a TCP alias"));
        }
        if self.tls {
            if self.upstream.is_none() {
                return Err(invalid("TLS routes need an HTTP upstream"));
            }
            if self.name.parse::<IpAddr>().is_ok() {
                return Err(invalid("TLS routes need a DNS hostname for SNI"));
            }
        }
        if let Some(upstream) = &mut self.upstream {
            *upstream = target(upstream)?.to_string();
        }
        self.owner.validate()?;
        if self.lease.is_some_and(|lease| lease.is_zero()) {
            return Err(invalid("lease must be positive"));
        }
        if let Some(tcp) = &mut self.tcp {
            if !tcp.bind.ip().is_loopback()
                || *tcp.bind.ip() == std::net::Ipv4Addr::new(127, 0, 0, 0)
            {
                return Err(invalid("TCP aliases must bind an IPv4 loopback address"));
            }
            if private && tcp.bind.port() != 0 {
                return Err(invalid("private TCP aliases need an ephemeral port"));
            }
            tcp.target = target(&tcp.target)?.to_string();
        }
        Ok(())
    }
}

/// A published route and its current lease and TCP endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RouteEntry {
    /// Registered settings, including the original alias bind request.
    pub route: Route,
    /// Absolute lease deadline in Unix milliseconds.
    pub expires_at_ms: Option<u64>,
    /// Bound alias endpoint, including its assigned port.
    pub tcp_addr: Option<SocketAddrV4>,
}

pub(crate) fn normalize_name(name: &str) -> Result<String, Error> {
    let name = name.strip_suffix('.').unwrap_or(name);
    let valid = name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    if valid {
        Ok(name.to_ascii_lowercase())
    } else {
        Err(invalid(format!("invalid DNS name {name:?}")))
    }
}

pub(crate) fn target(raw: &str) -> Result<Authority, Error> {
    let authority = raw
        .parse::<Authority>()
        .map_err(|_| invalid(format!("invalid upstream {raw:?}")))?;
    if authority.as_str() != raw
        || raw.contains('@')
        || authority.host().is_empty()
        || authority.port_u16().is_none_or(|port| port == 0)
    {
        return Err(invalid(format!(
            "upstream must be host:port with a nonzero port: {raw:?}"
        )));
    }
    Ok(authority)
}
