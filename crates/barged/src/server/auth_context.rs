//! Who may call: paired clients' request MACs, the tailnet allowlist, and what
//! is checked before a request body is read.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use barge_machine::{auth, source_upload};
use sha2::{Digest, Sha256};

use super::replay::{ReplayGuard, CLOCK_AHEAD_S, CLOCK_BEHIND_S};
use super::{failure, find_header, lock, Refusal, Request, Surface};
use crate::config::Serving;
use crate::state::{ClientRecord, DaemonState, LEGACY_CLIENT_ID};
use crate::{Allowlist, Clock, PeerLookup, PeerNode};

/// How long a signed `have` lets an older client at that address upload.
const UPLOAD_GRANT_MS: u64 = 600_000;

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
    pub(super) replay: Arc<ReplayGuard>,
    pub(super) refuse_unsigned_bodies: bool,
    pub(super) grants: Arc<UploadGrants>,
}

/// LAN auth headers naming a paired client. The MAC covers the body and is
/// checked with its digest.
struct LanHeaders<'a> {
    client: ClientRecord,
    key: Vec<u8>,
    timestamp: &'a str,
    seconds: u64,
    now: u64,
    nonce: &'a str,
    signature: &'a str,
}

impl LanHeaders<'_> {
    fn is_ahead(&self) -> bool {
        self.seconds > self.now.saturating_add(CLOCK_AHEAD_S)
    }

    fn verifies(&self, method: &str, url: &str, sha256: &str) -> bool {
        auth::verify_digest(
            &self.key,
            method,
            url,
            self.timestamp,
            self.nonce,
            sha256,
            self.signature,
        )
    }
}

/// What a paired request's timestamp settles before the rest of it is looked
/// at.
pub(super) enum HeadCheck {
    Usable,
    /// An earlier run could have been sent it: close the connection without a
    /// reply. Clients waiting for a machine to wake try again, and would give
    /// up on any HTTP refusal.
    Hold,
    /// Signed too far ahead. The refusal says so, and is signed for the client.
    Ahead(Refusal, auth::ResponseMac),
}

/// A caller who proved who they are, and whether to serve them: a refusal
/// reached after verifying a signature is sent signed, like any answer.
#[derive(Debug, Clone)]
pub(super) struct AuthorizedCaller {
    node: std::result::Result<PeerNode, Refusal>,
    response_mac: Option<auth::ResponseMac>,
}

impl AuthorizedCaller {
    pub(super) fn authenticate_response(
        self,
        response_mac: &mut Option<auth::ResponseMac>,
    ) -> std::result::Result<PeerNode, Refusal> {
        *response_mac = self.response_mac;
        self.node
    }
}

/// A caller whose signature over this body digest was verified before the body
/// was read.
#[derive(Debug)]
pub(super) struct Proven {
    pub(super) caller: AuthorizedCaller,
    pub(super) sha256: String,
}

pub(super) fn bad_digest() -> Refusal {
    (
        400,
        failure("bad_request", "missing or invalid body digest"),
    )
}

pub(super) fn refused() -> Refusal {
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

    /// What a request with a body must pass before it is read. A client that
    /// sends the body's digest has its signature verified now; one that does
    /// not is held to [`Self::precheck_undigested`].
    pub(super) fn screen_body(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        peer: SocketAddr,
        surface: Surface,
    ) -> std::result::Result<Option<Proven>, Refusal> {
        let digest = find_header(headers, source_upload::SHA256_HEADER)
            .filter(|_| headers_have_auth(headers));
        let Some(sha256) = digest else {
            self.precheck_undigested(headers, peer, surface)?;
            return Ok(None);
        };
        if auth::decode(sha256, 32).is_none() {
            return Err(bad_digest());
        }
        let caller =
            self.authorize_caller_digest(method, url, headers, sha256, Some(peer), surface)?;
        Ok(Some(Proven {
            caller,
            sha256: sha256.to_owned(),
        }))
    }

    /// The headers name a paired client with a fresh, unused nonce, or
    /// Tailscale vouches for the peer. Returns the paired client's id when it
    /// was the headers that passed.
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

    /// The gate for a body that comes without its digest, so nothing about it
    /// can be verified before it is read. Older clients send theirs this way,
    /// and only their headers are checked first. With `refuse_unsigned_bodies`
    /// set, only Tailscale's word for the peer will do.
    pub(super) fn precheck_undigested(
        &self,
        headers: &[(String, String)],
        peer: SocketAddr,
        surface: Surface,
    ) -> std::result::Result<Option<String>, Refusal> {
        if !self.refuse_unsigned_bodies {
            return self.precheck_caller(headers, Some(peer), surface);
        }
        match surface {
            Surface::Tailnet => self.authorize(Some(peer)).map(|_| None),
            Surface::Lan => Err((
                401,
                failure(
                    "not_authorized",
                    "this daemon reads a request body only after verifying its signed digest; update the client",
                ),
            )),
        }
    }

    /// The gate for an upload that carries no digest: the same, and
    /// a paired client must have signed a `have` from this address recently.
    pub(super) fn precheck_unsigned_upload(
        &self,
        headers: &[(String, String)],
        peer: SocketAddr,
        surface: Surface,
    ) -> std::result::Result<(), Refusal> {
        match self.precheck_undigested(headers, peer, surface)? {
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

    /// Settle what a request's head allows, before anything else is done with
    /// it.
    pub(super) fn check_head(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        content_length: usize,
    ) -> HeadCheck {
        if !headers_have_auth(headers) {
            return HeadCheck::Usable;
        }
        // Whatever cannot be read is refused where the request is authorized.
        let Ok(lan) = self.read_lan_headers(headers) else {
            return HeadCheck::Usable;
        };
        if !lan.is_ahead() {
            return if self.replay.predates_start(&lan.client.id, lan.seconds) {
                HeadCheck::Hold
            } else {
                HeadCheck::Usable
            };
        }
        let sha256 = if content_length == 0 {
            Some(auth::hex(&Sha256::digest(b"")))
        } else {
            find_header(headers, source_upload::SHA256_HEADER).map(str::to_owned)
        };
        match sha256 {
            Some(sha256) if lan.verifies(method, url, &sha256) => {
                let mac = auth::ResponseMac::new(&lan.key, lan.signature);
                HeadCheck::Ahead(self.refuse_ahead(&lan), mac)
            }
            // Without a digest the signature is checked once the body is read.
            _ => HeadCheck::Usable,
        }
    }

    /// Refuse a verified request signed too far ahead. One no more than a
    /// minute ahead is barred first, so it cannot be used once the daemon's
    /// clock gets there. A later one is not: the bar would outlast the client's
    /// corrected clock.
    fn refuse_ahead(&self, lan: &LanHeaders<'_>) -> Refusal {
        if lan.seconds <= lan.now.saturating_add(CLOCK_BEHIND_S) {
            self.replay.bar(&lan.client.id, lan.seconds, lan.now);
        }
        let message = format!(
            "clock skew: the client signed this request at {} and the daemon's clock reads {} \
             (Unix seconds), so the client is {} s ahead; at most {CLOCK_AHEAD_S} s is accepted. \
             Check time synchronisation on both machines.",
            lan.seconds,
            lan.now,
            lan.seconds.saturating_sub(lan.now),
        );
        (401, failure("clock_skew", message))
    }

    fn read_lan_headers<'a>(
        &self,
        headers: &'a [(String, String)],
    ) -> std::result::Result<LanHeaders<'a>, Refusal> {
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
        Ok(LanHeaders {
            client,
            key,
            timestamp,
            seconds,
            now: self.clock.now_unix_ms() / 1000,
            nonce,
            signature,
        })
    }

    /// Headers that may be authorized: not held, not too old, and with an
    /// unused nonce. One signed ahead is left for its signature to be checked.
    fn validate_lan_headers<'a>(
        &self,
        headers: &'a [(String, String)],
    ) -> std::result::Result<LanHeaders<'a>, Refusal> {
        let lan = self.read_lan_headers(headers)?;
        // One signed ahead is refused by name whatever else is true of it.
        if (!lan.is_ahead() && self.replay.predates_start(&lan.client.id, lan.seconds))
            || lan.now > lan.seconds.saturating_add(CLOCK_BEHIND_S)
            || auth::decode(lan.nonce, 16).is_none()
            || auth::decode(lan.signature, 32).is_none()
            || self.replay.seen(&lan.client.id, lan.nonce, lan.now)
        {
            return Err(refused());
        }
        Ok(lan)
    }

    pub(super) fn authorize_caller(
        &self,
        request: &Request,
        peer: Option<SocketAddr>,
        surface: Surface,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        if let Some(caller) = &request.proven {
            return Ok(caller.clone());
        }
        self.authorize_caller_digest(
            &request.method,
            &request.url,
            &request.headers,
            &auth::hex(&Sha256::digest(request.body.as_bytes())),
            peer,
            surface,
        )
    }

    /// Like [`Self::authorize_caller`], but only a paired client's signature
    /// counts.
    pub(super) fn authorize_signed(
        &self,
        request: &Request,
    ) -> std::result::Result<AuthorizedCaller, Refusal> {
        if let Some(caller) = &request.proven {
            if caller.response_mac.is_some() {
                return Ok(caller.clone());
            }
        }
        self.authorize_lan_digest(
            &request.method,
            &request.url,
            &request.headers,
            &auth::hex(&Sha256::digest(request.body.as_bytes())),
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
                node: Ok(node),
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
                    let signed = self.authorize_lan_digest(method, url, headers, sha256)?;
                    caller.response_mac = signed.response_mac;
                    caller.node = signed.node.and(caller.node);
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
        if !lan.verifies(method, url, sha256) {
            return Err(refused());
        }
        let response_mac = Some(auth::ResponseMac::new(&lan.key, lan.signature));
        if lan.is_ahead() {
            return Ok(AuthorizedCaller {
                node: Err(self.refuse_ahead(&lan)),
                response_mac,
            });
        }
        match self
            .replay
            .admit(&lan.client.id, lan.nonce, lan.seconds, lan.now)
        {
            Ok(true) => {}
            Ok(false) => return Err(refused()),
            Err(error) => {
                eprintln!("barged: cannot record an accepted request: {error}");
                return Err((500, failure("internal", "cannot record the request")));
            }
        }
        Ok(AuthorizedCaller {
            node: Ok(PeerNode::new(lan.client.id, lan.client.name)),
            response_mac,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
