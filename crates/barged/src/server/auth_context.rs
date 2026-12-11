//! Who may call: paired clients' request MACs, the tailnet allowlist, and what
//! is checked before a request body is read.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use barge_machine::auth;
use sha2::{Digest, Sha256};

use super::{failure, find_header, lock, Refusal, Request, Surface};
use crate::config::Serving;
use crate::state::{ClientRecord, DaemonState, LEGACY_CLIENT_ID};
use crate::{Allowlist, Clock, PeerLookup, PeerNode};

/// How far a request's timestamp may be from the daemon's clock, and so how
/// long its nonce is remembered.
const CLOCK_WINDOW_S: u64 = 60;
/// Nonces remembered per client inside that window.
const MAX_NONCES_PER_CLIENT: usize = 10_000;
/// How long a signed `have` lets an older client at that address upload.
const UPLOAD_GRANT_MS: u64 = 600_000;

/// Nonces seen inside the replay window, capped per client so that one client
/// cannot fill the cache for the rest. Only verified requests are recorded.
#[derive(Debug)]
pub(super) struct NonceCache {
    per_client: usize,
    clients: Mutex<HashMap<String, HashMap<String, u64>>>,
}

impl Default for NonceCache {
    fn default() -> Self {
        Self::capped(MAX_NONCES_PER_CLIENT)
    }
}

impl NonceCache {
    fn capped(per_client: usize) -> Self {
        Self {
            per_client,
            clients: Mutex::default(),
        }
    }

    fn seen(&self, client: &str, nonce: &str, now_s: u64) -> bool {
        lock(&self.clients)
            .get(client)
            .and_then(|nonces| nonces.get(nonce))
            .is_some_and(|expiry| *expiry >= now_s)
    }

    /// Record `nonce`. False when it was already used or the client's share
    /// of the cache is full.
    fn admit(&self, client: &str, nonce: &str, expiry_s: u64, now_s: u64) -> bool {
        let mut clients = lock(&self.clients);
        let nonces = clients.entry(client.to_owned()).or_default();
        nonces.retain(|_, expiry| *expiry >= now_s);
        if nonces.len() >= self.per_client || nonces.contains_key(nonce) {
            return false;
        }
        nonces.insert(nonce.to_owned(), expiry_s);
        true
    }
}

/// Clients that recently proved themselves from an address with a signed
/// `have`. An older client signs an upload only over its whole body, so this is
/// what is checked before such a body is read.
#[derive(Debug, Default)]
pub(super) struct UploadGrants(Mutex<HashMap<(String, IpAddr), u64>>);

impl UploadGrants {
    fn record(&self, client: &str, source: IpAddr, now_ms: u64) {
        let mut grants = lock(&self.0);
        grants.retain(|_, until| *until > now_ms);
        grants.insert(
            (client.to_owned(), source),
            now_ms.saturating_add(UPLOAD_GRANT_MS),
        );
    }

    fn holds(&self, client: &str, source: IpAddr, now_ms: u64) -> bool {
        lock(&self.0)
            .get(&(client.to_owned(), source))
            .is_some_and(|until| *until > now_ms)
    }
}

/// Caller-authorization state, cloned into the threads that read uploads.
#[derive(Clone)]
pub(super) struct AuthContext {
    pub(super) peers: Arc<dyn PeerLookup>,
    pub(super) allowlist: Allowlist,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) state: Arc<DaemonState>,
    pub(super) serving: Serving,
    /// When this daemon started, in Unix seconds. Its nonce cache is empty of
    /// anything signed before, so older requests are refused outright.
    pub(super) started_s: u64,
    pub(super) nonces: Arc<NonceCache>,
    pub(super) grants: Arc<UploadGrants>,
}

/// LAN auth headers naming a paired client, inside the clock window and with an
/// unused nonce. The MAC itself covers the body and is checked with its digest.
struct ValidatedLanHeaders<'a> {
    client: ClientRecord,
    key: Vec<u8>,
    timestamp: &'a str,
    seconds: u64,
    now: u64,
    nonce: &'a str,
    signature: &'a str,
}

#[derive(Debug)]
pub(super) struct AuthorizedCaller {
    node: PeerNode,
    response_mac: Option<auth::ResponseMac>,
}

impl AuthorizedCaller {
    pub(super) fn authenticate_response(
        self,
        response_mac: &mut Option<auth::ResponseMac>,
    ) -> PeerNode {
        *response_mac = self.response_mac;
        self.node
    }
}

fn refused() -> Refusal {
    (401, failure("not_authorized", "authentication failed"))
}

pub(super) fn headers_have_auth(headers: &[(String, String)]) -> bool {
    find_header(headers, auth::SIGNATURE).is_some()
        || find_header(headers, auth::TIMESTAMP).is_some()
        || find_header(headers, auth::NONCE).is_some()
        || find_header(headers, auth::CLIENT_ID).is_some()
}

impl AuthContext {
    fn has_lan(&self) -> bool {
        matches!(self.serving, Serving::Lan | Serving::Both)
    }

    /// The gate every body passes before it is read: the headers name a paired
    /// client with a fresh, unused nonce, or Tailscale vouches for the peer.
    /// Returns the paired client's id when it was the headers that passed.
    /// The full MAC is still checked once the body's digest is known.
    pub(super) fn precheck_caller(
        &self,
        headers: &[(String, String)],
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<Option<String>, Refusal> {
        let paired = || {
            self.validate_lan_headers(headers)
                .map(|lan| Some(lan.client.id))
        };
        let tailnet = || self.authorize(peer).map(|_| None);
        match surface {
            Surface::Lan => paired(),
            Surface::Tailnet if self.has_lan() && headers_have_auth(headers) => {
                paired().or_else(|_| tailnet())
            }
            Surface::Tailnet => tailnet(),
        }
    }

    /// The gate for an upload that carries no digest: the usual precheck, and
    /// a paired client must have signed a `have` from this address recently.
    pub(super) fn precheck_unsigned_upload(
        &self,
        headers: &[(String, String)],
        peer: SocketAddr,
        surface: Surface,
    ) -> std::result::Result<(), Refusal> {
        match self.precheck_caller(headers, Some(peer), surface)? {
            Some(client)
                if !self
                    .grants
                    .holds(&client, peer.ip(), self.clock.now_unix_ms()) =>
            {
                Err((
                    401,
                    failure(
                        "not_authorized",
                        "an upload without a signed digest must follow a signed have from the same address",
                    ),
                ))
            }
            _ => Ok(()),
        }
    }

    /// Remember that `caller` signed a `have` from `source`.
    pub(super) fn grant_upload(&self, caller: &PeerNode, source: IpAddr) {
        self.grants
            .record(&caller.stable_id, source, self.clock.now_unix_ms());
    }

    fn validate_lan_headers<'a>(
        &self,
        headers: &'a [(String, String)],
    ) -> std::result::Result<ValidatedLanHeaders<'a>, Refusal> {
        let client_id = find_header(headers, auth::CLIENT_ID).unwrap_or(LEGACY_CLIENT_ID);
        let client = self
            .state
            .find_client(client_id)
            .map_err(|error| {
                eprintln!("barged: cannot read paired clients: {error}");
                (500, failure("internal", "cannot read paired clients"))
            })?
            .ok_or_else(refused)?;
        let key = client.key_bytes().ok_or_else(|| {
            eprintln!("barged: stored key for client {:?} is invalid", client.id);
            (500, failure("internal", "invalid stored client key"))
        })?;
        let timestamp = find_header(headers, auth::TIMESTAMP).ok_or_else(refused)?;
        let nonce = find_header(headers, auth::NONCE).ok_or_else(refused)?;
        let signature = find_header(headers, auth::SIGNATURE).ok_or_else(refused)?;
        let seconds: u64 = timestamp.parse().map_err(|_| refused())?;
        let now = self.clock.now_unix_ms() / 1000;
        if seconds < self.started_s
            || seconds.abs_diff(now) > CLOCK_WINDOW_S
            || auth::decode(nonce, 16).is_none()
            || auth::decode(signature, 32).is_none()
            || self.nonces.seen(&client.id, nonce, now)
        {
            return Err(refused());
        }
        Ok(ValidatedLanHeaders {
            client,
            key,
            timestamp,
            seconds,
            now,
            nonce,
            signature,
        })
    }

    pub(super) fn authorize_caller(
        &self,
        request: &Request,
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        self.authorize_caller_digest(
            &request.method,
            &request.url,
            &request.headers,
            &auth::hex(&Sha256::digest(request.body.as_bytes())),
            peer,
            surface,
        )
    }

    pub(super) fn authorize_caller_digest(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        sha256: &str,
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        let tailnet = || {
            self.authorize(peer).map(|node| AuthorizedCaller {
                node,
                response_mac: None,
            })
        };
        match surface {
            Surface::Lan => self.authorize_lan_digest(method, url, headers, sha256),
            Surface::Tailnet if self.has_lan() => self
                .authorize_lan_digest(method, url, headers, sha256)
                .or_else(|_| tailnet()),
            Surface::Tailnet => {
                let mut caller = tailnet()?;
                // A tailnet-only listener still requires whois. A valid
                // paired key also lets it authenticate the response.
                if headers_have_auth(headers) {
                    caller.response_mac = self
                        .authorize_lan_digest(method, url, headers, sha256)?
                        .response_mac;
                }
                Ok(caller)
            }
        }
    }

    pub(super) fn authorize(
        &self,
        peer: Option<SocketAddr>,
    ) -> std::result::Result<PeerNode, Refusal> {
        let Some(peer) = peer else {
            return Err((
                403,
                failure("not_authorized", "the request carries no peer address"),
            ));
        };
        let node = self.peers.identify(peer).map_err(|error| {
            (
                403,
                failure(
                    "not_authorized",
                    format!("cannot identify the caller at {peer}: {error}"),
                ),
            )
        })?;
        if !self.allowlist.accepts(&node) {
            return Err((
                403,
                failure(
                    "not_authorized",
                    format!(
                        "node {:?} ({}) is not on the allowlist",
                        node.name, node.stable_id
                    ),
                ),
            ));
        }
        Ok(node)
    }

    pub(super) fn authorize_lan_digest(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        sha256: &str,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        let lan = self.validate_lan_headers(headers)?;
        if !auth::verify_digest(
            &lan.key,
            method,
            url,
            lan.timestamp,
            lan.nonce,
            sha256,
            lan.signature,
        ) || !self.nonces.admit(
            &lan.client.id,
            lan.nonce,
            lan.seconds.saturating_add(CLOCK_WINDOW_S),
            lan.now,
        ) {
            return Err(refused());
        }
        Ok(AuthorizedCaller {
            node: PeerNode::new(lan.client.id, lan.client.name),
            response_mac: Some(auth::ResponseMac::new(&lan.key, lan.signature)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_client_cannot_fill_the_nonce_cache_for_another() {
        let cache = NonceCache::capped(2);
        assert!(cache.admit("noisy", "a", 100, 50));
        assert!(!cache.admit("noisy", "a", 100, 50), "a replay");
        assert!(cache.admit("noisy", "b", 100, 50));
        assert!(!cache.admit("noisy", "c", 100, 50), "its share is full");
        assert!(cache.admit("quiet", "c", 100, 50));
        assert!(cache.seen("noisy", "a", 50));
        assert!(!cache.seen("quiet", "a", 50));
        // Expiry frees the share.
        assert!(cache.admit("noisy", "c", 200, 101));
    }

    #[test]
    fn an_upload_grant_is_for_one_client_at_one_address_for_a_while() {
        let grants = UploadGrants::default();
        let here: IpAddr = [192, 0, 2, 1].into();
        let there: IpAddr = [192, 0, 2, 2].into();
        grants.record("mac", here, 1_000);
        assert!(grants.holds("mac", here, 1_000 + UPLOAD_GRANT_MS - 1));
        assert!(!grants.holds("mac", here, 1_000 + UPLOAD_GRANT_MS));
        assert!(!grants.holds("mac", there, 1_000));
        assert!(!grants.holds("deck", here, 1_000));
    }
}
