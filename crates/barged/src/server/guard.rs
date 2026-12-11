//! Refusing browsers: every TCP request is checked before it is routed.
//!
//! No Barge client is a web page, so any `Origin` header is refused. A `Host`
//! that is not one of this machine's names or addresses is refused too, which
//! is what stops DNS rebinding: a page whose name was repointed here still
//! sends that name.

use std::net::IpAddr;

use super::{failure, find_header, lock, Daemon, Refusal};
use crate::config::{os_hostname, TailnetListen};

/// Suffixes a home network gives its own hosts; none is publicly delegated.
const LOCAL_SUFFIXES: [&str; 5] = ["local", "lan", "home", "home.arpa", "localdomain"];

pub(super) fn browser_refusal() -> Refusal {
    (
        403,
        failure("not_authorized", "browser requests are not accepted"),
    )
}

/// The host part of a `Host` header, without port, brackets or final dot.
fn host_name(value: &str) -> &str {
    let value = value.trim();
    let name = if let Some(rest) = value.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        match value.split_once(':') {
            Some((name, port)) if !port.contains(':') => name,
            _ => value,
        }
    };
    name.trim_end_matches('.')
}

/// Whether `name` is `own`, or `own`'s first label alone or on a local suffix.
fn names_host(name: &str, own: &str) -> bool {
    let own = own.trim().trim_end_matches('.').to_ascii_lowercase();
    let Some(short) = own.split('.').next().filter(|short| !short.is_empty()) else {
        return false;
    };
    name == own
        || name.strip_prefix(short).is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix('.')
                    .is_some_and(|suffix| LOCAL_SUFFIXES.contains(&suffix))
        })
}

impl Daemon {
    /// Refuse a request a web page could have sent.
    pub(super) fn refuse_browser(
        &self,
        headers: &[(String, String)],
    ) -> std::result::Result<(), Refusal> {
        if find_header(headers, "origin").is_some() {
            return Err(browser_refusal());
        }
        let mut hosts = headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("host"));
        match (hosts.next(), hosts.next()) {
            (Some((_, host)), None) if self.is_own_host(host) => Ok(()),
            (host, _) => {
                let host = host.map_or("", |(_, value)| value.as_str());
                Err((
                    403,
                    failure(
                        "not_authorized",
                        format!(
                            "Host {host:?} is not one of this machine's names or addresses; add the name to \"hosts\" in barged's config"
                        ),
                    ),
                ))
            }
        }
    }

    /// Whether `ip` is loopback or on one of this machine's interfaces.
    pub(super) fn is_local_address(&self, ip: IpAddr) -> bool {
        ip.is_loopback() || (!ip.is_unspecified() && self.network.interface_for(ip).interface_found)
    }

    fn is_own_host(&self, header: &str) -> bool {
        let name = host_name(header).to_ascii_lowercase();
        if name == "localhost"
            || self
                .hosts
                .iter()
                .map(String::as_str)
                .chain([self.display_name.as_str()])
                .any(|own| host_name(own).eq_ignore_ascii_case(&name))
        {
            return true;
        }
        let (bound, identity) = self
            .tailnet
            .as_ref()
            .map(|side| {
                let side = lock(side);
                (side.bound(), side.identity().cloned())
            })
            .unwrap_or_default();
        if let Ok(ip) = name.parse::<IpAddr>() {
            let configured = match self.tailnet_listen {
                Some(TailnetListen::Addr(addr)) => Some(addr.ip()),
                _ => None,
            };
            return self.is_local_address(ip)
                || (!ip.is_unspecified()
                    && (ip == self.listen.ip()
                        || Some(ip) == configured
                        || bound.is_some_and(|addr| addr.ip() == ip)));
        }
        if os_hostname().is_some_and(|own| names_host(&name, &own)) {
            return true;
        }
        identity
            .or_else(|| self.node_status.as_ref()?.status().ok())
            .and_then(|node| node.dns_name)
            .is_some_and(|own| names_host(&name, &own))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_header_is_read_without_port_brackets_or_final_dot() {
        for (header, name) in [
            ("pc.local:9777", "pc.local"),
            ("pc.local.", "pc.local"),
            ("127.0.0.1:9777", "127.0.0.1"),
            ("[::1]:9777", "::1"),
            ("fd7a::1", "fd7a::1"),
        ] {
            assert_eq!(host_name(header), name, "{header}");
        }
    }

    #[test]
    fn a_machine_answers_to_its_own_name_and_no_public_lookalike() {
        for name in ["pc", "pc.local", "pc.lan", "pc.home.arpa"] {
            assert!(names_host(name, "PC"), "{name}");
        }
        assert!(names_host("pc.tail1234.ts.net", "pc.tail1234.ts.net"));
        assert!(names_host("pc", "pc.tail1234.ts.net"));
        for name in [
            "pc.example.com",
            "pcx",
            "evil.pc",
            "pc.tail1234.ts.net.evil",
        ] {
            assert!(!names_host(name, "pc"), "{name}");
        }
    }
}
