//! Source probes and uploads. Their bodies are large or slow to answer, so each
//! runs on its own thread, in a slot taken only after the caller is checked.

use std::collections::HashMap;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use barge_machine::{
    auth, source_upload, RunHaveRequest, RunUploadRequest, RUN_HAVE_REQUEST_SCHEMA,
    RUN_UPLOAD_REQUEST_SCHEMA,
};
use sha2::{Digest, Sha256};

use super::auth_context::{bad_digest, AuthContext};
use super::{
    encode, failure, find_header, lock, parse_document, read_request_body, refuse_unread,
    run_refusal, schema_mismatch, write_authenticated_json, Answer, Daemon, Refusal, RequestBody,
    RequestHead, Surface, MAX_BODY,
};
use crate::runs::{RunError, RunManager};
use crate::PeerNode;

/// The largest request body accepted on `POST /v1/runs/upload` (64 MiB).
const MAX_UPLOAD_BODY: u64 = 64 * 1024 * 1024;
const UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);
const SOURCE_UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(600);
/// Concurrent `have` and upload handlers, and how many one source may hold.
const MAX_SLOTS: usize = 4;
const MAX_SLOTS_PER_SOURCE: usize = 3;
/// How long shutdown waits for handlers once they have stopped reading.
pub(super) const DRAIN_WAIT: Duration = Duration::from_secs(20);
const HAVE_PATH: &str = "/v1/runs/have";
const UPLOAD_PATH: &str = "/v1/runs/upload";

/// The paths served here.
pub(super) fn is_upload_path(path: &str) -> bool {
    matches!(path, HAVE_PATH | UPLOAD_PATH | source_upload::PATH)
}

/// The handlers holding a slot, which are all that can still authorize a
/// request once the request workers have stopped.
#[derive(Debug, Default, Clone)]
pub(super) struct UploadSlots(Arc<Slots>);

#[derive(Debug, Default)]
struct Slots {
    held: Mutex<Held>,
    freed: Condvar,
}

#[derive(Debug, Default)]
struct Held {
    next: u64,
    /// Each handler's source and the connection it reads from.
    handlers: HashMap<u64, (IpAddr, Option<TcpStream>)>,
}

struct UploadSlot {
    slots: UploadSlots,
    id: u64,
}

impl UploadSlots {
    fn try_acquire(&self, source: IpAddr, stream: Option<TcpStream>) -> Option<UploadSlot> {
        let mut held = lock(&self.0.held);
        let from_source = held
            .handlers
            .values()
            .filter(|(from, _)| *from == source)
            .count();
        if held.handlers.len() >= MAX_SLOTS || from_source >= MAX_SLOTS_PER_SOURCE {
            return None;
        }
        held.next += 1;
        let id = held.next;
        held.handlers.insert(id, (source, stream));
        Some(UploadSlot {
            slots: self.clone(),
            id,
        })
    }

    /// Stop every handler reading, then wait for them all to finish. One that
    /// already has its body still authorizes and answers it. False when one is
    /// still running after `wait`.
    pub(super) fn drain(&self, wait: Duration) -> bool {
        let held = lock(&self.0.held);
        for stream in held
            .handlers
            .values()
            .filter_map(|(_, stream)| stream.as_ref())
        {
            // Wakes a blocked read, and leaves the answer able to be sent.
            let _ = stream.shutdown(Shutdown::Read);
        }
        let (held, _) = self
            .0
            .freed
            .wait_timeout_while(held, wait, |held| !held.handlers.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        held.handlers.is_empty()
    }
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        lock(&self.slots.0.held).handlers.remove(&self.id);
        self.slots.0.freed.notify_all();
    }
}

/// What let this request's body be read.
enum Proof {
    /// The MAC over this body digest was verified, so the body must match it.
    Digest { sha256: String, caller: PeerNode },
    /// Only the headers were checked; the MAC is verified over the body.
    Headers,
}

impl Daemon {
    /// Check the caller from the headers, then read and answer on a new thread.
    pub(super) fn handle_upload(
        &self,
        mut stream: TcpStream,
        head: RequestHead,
        peer: SocketAddr,
        surface: Surface,
    ) {
        let auth = self.auth_context();
        let mut response_mac = None;
        let admitted = prove(&auth, &head, (peer, surface), &mut response_mac).and_then(|proof| {
            if !self.runs.is_enabled() {
                return Err(run_refusal(RunError::Disabled));
            }
            let slot = self
                .upload_slots
                .try_acquire(peer.ip(), stream.try_clone().ok())
                .ok_or_else(|| {
                    (
                        503,
                        failure(
                            "service_unavailable",
                            "too many concurrent upload or have requests",
                        ),
                    )
                })?;
            Ok((proof, slot))
        });
        let (proof, slot) = match admitted {
            Ok(admitted) => admitted,
            Err((status, body)) => {
                refuse_unread(&mut stream, &head, status, &body, response_mac.as_ref());
                return;
            }
        };
        let runs = Arc::clone(&self.runs);
        std::thread::spawn(move || {
            let _slot = slot;
            let answer = receive(
                &runs,
                &auth,
                head,
                &mut stream,
                (peer, surface),
                proof,
                &mut response_mac,
            );
            let (status, body) = answer.unwrap_or_else(|refusal| refusal);
            write_authenticated_json(&mut stream, status, &body, response_mac.as_ref());
        });
    }
}

/// Everything checked before a byte of the body is read.
fn prove(
    auth: &AuthContext,
    head: &RequestHead,
    (peer, surface): (SocketAddr, Surface),
    response_mac: &mut Option<auth::ResponseMac>,
) -> std::result::Result<Proof, Refusal> {
    let path = head.path();
    let digest = find_header(&head.headers, source_upload::SHA256_HEADER);
    let Some(sha256) = digest else {
        if path == UPLOAD_PATH {
            auth.precheck_unsigned_upload(&head.headers, peer, surface)?;
        } else {
            auth.precheck_undigested(&head.headers, peer, surface)?;
        }
        // A source upload is only ever signed by its digest.
        if path == source_upload::PATH {
            return Err(bad_digest());
        }
        return Ok(Proof::Headers);
    };
    if auth::decode(sha256, 32).is_none() {
        return Err(bad_digest());
    }
    let caller = auth
        .authorize_caller_digest(
            &head.method,
            &head.url,
            &head.headers,
            sha256,
            Some(peer),
            surface,
        )?
        .authenticate_response(response_mac)?;
    Ok(Proof::Digest {
        sha256: sha256.to_owned(),
        caller,
    })
}

fn receive(
    runs: &RunManager,
    auth: &AuthContext,
    head: RequestHead,
    stream: &mut TcpStream,
    (peer, surface): (SocketAddr, Surface),
    proof: Proof,
    response_mac: &mut Option<auth::ResponseMac>,
) -> Answer {
    let path = head.path().to_owned();
    if path == source_upload::PATH {
        let Proof::Digest { sha256, .. } = proof else {
            return Err(bad_digest());
        };
        // The receiver verifies the signed digest before applying anything.
        let length = head.content_length as u64;
        let deadline = Instant::now() + SOURCE_UPLOAD_READ_TIMEOUT;
        let mut body = RequestBody::new(stream, &head, deadline);
        let response = runs
            .upload_source(&mut body, length, &sha256)
            .map_err(run_refusal)?;
        return Ok((200, encode(&response)?));
    }
    let (max_body, deadline) = if path == UPLOAD_PATH {
        (MAX_UPLOAD_BODY, Instant::now() + UPLOAD_READ_TIMEOUT)
    } else {
        (MAX_BODY, head.deadline)
    };
    let request = read_request_body(stream, head, max_body, deadline)?;
    let caller = match proof {
        Proof::Digest { sha256, caller } => {
            if auth::hex(&Sha256::digest(request.body.as_bytes())) != sha256 {
                return Err(bad_digest());
            }
            caller
        }
        Proof::Headers => auth
            .authorize_caller(&request, Some(peer), surface)?
            .authenticate_response(response_mac)?,
    };
    if path == HAVE_PATH && response_mac.is_some() {
        auth.grant_upload(&caller, peer.ip());
    }
    if path == UPLOAD_PATH {
        return upload(runs, &request.body);
    }
    let source = request
        .url
        .split_once('?')
        .is_some_and(|(_, query)| query.split(['&', '#']).any(|item| item == "source=1"));
    have(runs, &request.body, source)
}

fn have(runs: &RunManager, body: &str, advertise_seed: bool) -> Answer {
    let document: RunHaveRequest = parse_document(body)?;
    if document.schema != RUN_HAVE_REQUEST_SCHEMA {
        return Err(schema_mismatch(RUN_HAVE_REQUEST_SCHEMA, &document.schema));
    }
    let mut response = runs.have(&document).map_err(run_refusal)?;
    if !advertise_seed {
        response.max_seed_bytes = None;
    }
    Ok((200, encode(&response)?))
}

fn upload(runs: &RunManager, body: &str) -> Answer {
    let document: RunUploadRequest = parse_document(body)?;
    if document.schema != RUN_UPLOAD_REQUEST_SCHEMA {
        return Err(schema_mismatch(RUN_UPLOAD_REQUEST_SCHEMA, &document.schema));
    }
    let response = runs.upload(&document).map_err(run_refusal)?;
    Ok((200, encode(&response)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_source_cannot_take_every_upload_slot() {
        let slots = UploadSlots::default();
        let noisy: IpAddr = [192, 0, 2, 1].into();
        let quiet: IpAddr = [192, 0, 2, 2].into();
        let held: Vec<_> = (0..MAX_SLOTS_PER_SOURCE)
            .map(|_| slots.try_acquire(noisy, None).unwrap())
            .collect();
        assert!(slots.try_acquire(noisy, None).is_none());
        let other = slots.try_acquire(quiet, None).unwrap();
        assert!(
            slots.try_acquire(quiet, None).is_none(),
            "all slots are taken"
        );
        drop((held, other));
        assert!(slots.try_acquire(noisy, None).is_some());
    }

    #[test]
    fn draining_waits_for_every_handler_and_says_when_one_stays() {
        let slots = UploadSlots::default();
        let slot = slots.try_acquire([192, 0, 2, 1].into(), None).unwrap();
        assert!(!slots.drain(Duration::from_millis(10)));
        let release = std::thread::spawn(move || drop(slot));
        assert!(slots.drain(Duration::from_secs(5)));
        release.join().unwrap();
    }
}
