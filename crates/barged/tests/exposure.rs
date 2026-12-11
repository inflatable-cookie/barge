//! What a caller who has proved nothing can do to a LAN daemon: not delay
//! others, not have a body read, not fill the pairing queue, and not replay a
//! request across a restart.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use barge::testing::TempDir;
use barge_machine::{auth, source_upload, DaemonClient};
use barged::config::Config;
use barged::{
    Clock, Daemon, PeerError, PeerLookup, PeerNode, PowerBackend, PowerController, PowerTransition,
};
use sha2::{Digest, Sha256};

const KEY: [u8; 32] = [0x51; 32];
const START_S: u64 = 1_700_000_000;

#[derive(Debug)]
struct Nobody;

impl PeerLookup for Nobody {
    fn identify(&self, _peer: SocketAddr) -> Result<PeerNode, PeerError> {
        Err(PeerError::new("no tailnet here"))
    }
}

#[derive(Debug)]
struct NoPower;

impl PowerBackend for NoPower {
    fn perform(
        &self,
        _action: barge_machine::PowerActionKind,
    ) -> barged::Result<Box<dyn PowerTransition>> {
        Err(barged::Error::new("no power in this test"))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> barged::Result<barged::IdleInhibitor> {
        Err(barged::Error::new("no sleep lock in this test"))
    }
}

struct FixedClock(AtomicU64);

impl Clock for FixedClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Server {
    clock: Arc<FixedClock>,
    address: SocketAddr,
    running: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    /// A LAN daemon keeping its state in `temp`, with its clock at `now_s`.
    fn start(temp: &TempDir, now_s: u64) -> Self {
        Self::configured(temp, now_s, false)
    }

    fn configured(temp: &TempDir, now_s: u64, refuse_unsigned_bodies: bool) -> Self {
        let extra = serde_json::json!({ "refuse_unsigned_bodies": refuse_unsigned_bodies });
        Self::with(temp, now_s, &extra)
    }

    /// The same daemon with `extra` added to its config.
    fn with(temp: &TempDir, now_s: u64, extra: &serde_json::Value) -> Self {
        let key_file = temp.child("lan.key");
        if !key_file.exists() {
            auth::write_key(&key_file, &auth::hex(&KEY)).unwrap();
        }
        let mut config = serde_json::json!({
            "listen": "127.0.0.1:0",
            "mode": "lan",
            "key_file": key_file,
            "state_dir": temp.child("state"),
        });
        let extra = extra.as_object().unwrap().clone();
        config.as_object_mut().unwrap().extend(extra);
        let config = Config::parse(&serde_json::to_vec(&config).unwrap()).unwrap();
        let clock = Arc::new(FixedClock(AtomicU64::new(now_s * 1000)));
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let daemon = Daemon::new(&config, controller, Arc::new(Nobody), clock.clone()).unwrap();
        let listener = daemon.bind().unwrap();
        let address = listener.local_addr().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let handle = thread::spawn(move || daemon.serve(listener, &flag).unwrap());
        Self {
            clock,
            address,
            running,
            handle: Some(handle),
        }
    }

    fn set_clock(&self, now_s: u64) {
        self.clock.0.store(now_s * 1000, Ordering::SeqCst);
    }

    /// Send `request` as written and return the status line's code.
    fn status(&self, request: &str) -> u16 {
        let response = self.reply(request).expect("no reply");
        response.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// Send `request` as written and return the response, or `None` when the
    /// daemon closes without one. Only what is given is sent, and the
    /// connection stays open for more.
    fn reply(&self, request: &str) -> Option<String> {
        let mut stream = TcpStream::connect(self.address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        match stream.read_to_string(&mut response) {
            Ok(_) => {}
            // Closing on unread bytes resets the connection.
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("cannot read the response: {error}"),
        }
        (!response.is_empty()).then_some(response)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn signed_state(at_s: u64, nonce: u8) -> String {
    let timestamp = at_s.to_string();
    let nonce = auth::hex(&[nonce; 16]);
    let signature = auth::sign(&KEY, "GET", "/v1/state", &timestamp, &nonce, b"").unwrap();
    format!(
        "GET /v1/state HTTP/1.1\r\nHost: 127.0.0.1\r\n{}: {timestamp}\r\n{}: {nonce}\r\n{}: {signature}\r\n\r\n",
        auth::TIMESTAMP,
        auth::NONCE,
        auth::SIGNATURE
    )
}

#[test]
fn idle_connections_do_not_delay_state() {
    let temp = TempDir::new("barged-exposure-idle").unwrap();
    let server = Server::start(&temp, START_S);
    let _silent = TcpStream::connect(server.address).unwrap();
    let mut half = TcpStream::connect(server.address).unwrap();
    half.write_all(b"POST /v1/pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100\r\n\r\n")
        .unwrap();
    // `status` gives up after a second.
    assert_eq!(server.status(&signed_state(START_S, 1)), 200);
}

#[test]
fn an_upload_without_a_good_signature_is_refused_before_its_body_is_read() {
    let temp = TempDir::new("barged-exposure-upload").unwrap();
    let server = Server::start(&temp, START_S);
    let digest = auth::hex(&[7; 32]);
    let timestamp = START_S.to_string();
    let auth_headers = |signature: &str| {
        format!(
            "{}: {timestamp}\r\n{}: {}\r\n{}: {signature}\r\n",
            auth::TIMESTAMP,
            auth::NONCE,
            auth::hex(&[2; 16]),
            auth::SIGNATURE
        )
    };
    let wrong = auth_headers(&auth::hex(&[3; 32]));
    let digest_header = |value: &str| format!("{}: {value}\r\n", source_upload::SHA256_HEADER);
    for path in ["/v1/runs/upload", source_upload::PATH] {
        for headers in [
            // Unsigned.
            String::new(),
            digest_header(&digest),
            // A digest whose signature does not verify.
            format!("{wrong}{}", digest_header(&digest)),
        ] {
            assert_eq!(server.status(&announced(path, &headers)), 401, "{headers}");
        }
    }
    // Well-formed headers and no digest: an older client's upload needs a
    // signed `have` first, and a source upload is only signed by its digest.
    assert_eq!(server.status(&announced("/v1/runs/upload", &wrong)), 401);
    assert_eq!(server.status(&announced(source_upload::PATH, &wrong)), 400);
    // The same holds for any other request that carries a body.
    assert_eq!(server.status(&announced("/v1/runs/start", "")), 401);
}

/// A POST that announces a large body and never sends it.
fn announced(path: &str, headers: &str) -> String {
    format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1000000\r\n{headers}\r\n")
}

#[test]
fn a_forged_signature_over_a_digest_is_refused_before_the_body_is_read() {
    let temp = TempDir::new("barged-exposure-forged").unwrap();
    let server = Server::start(&temp, START_S);
    // Everything an observer can copy or invent: the headers are well formed
    // and only the signature is wrong.
    let headers = format!(
        "{}: {START_S}\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n",
        auth::TIMESTAMP,
        auth::NONCE,
        auth::hex(&[2; 16]),
        auth::SIGNATURE,
        auth::hex(&[3; 32]),
        source_upload::SHA256_HEADER,
        auth::hex(&[7; 32]),
    );
    for path in [
        "/v1/power",
        "/v1/runs/start",
        "/v1/runs/have",
        "/v1/runs/upload",
        source_upload::PATH,
    ] {
        assert_eq!(server.status(&announced(path, &headers)), 401, "{path}");
    }
}

#[test]
fn a_body_signed_by_its_digest_must_be_the_one_sent() {
    let temp = TempDir::new("barged-exposure-digest").unwrap();
    let server = Server::start(&temp, START_S);
    let signed = serde_json::json!({ "schema": barge_machine::CANCEL_SCHEMA }).to_string();
    let request = |sent: &str, nonce: u8| {
        let timestamp = START_S.to_string();
        let nonce = auth::hex(&[nonce; 16]);
        let path = "/v1/power/cancel";
        let signature =
            auth::sign(&KEY, "POST", path, &timestamp, &nonce, signed.as_bytes()).unwrap();
        format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n{}: {timestamp}\r\n{}: {nonce}\r\n{}: {signature}\r\n{}: {}\r\n\r\n{sent}",
            sent.len(),
            auth::TIMESTAMP,
            auth::NONCE,
            auth::SIGNATURE,
            source_upload::SHA256_HEADER,
            auth::hex(&Sha256::digest(&signed)),
        )
    };
    assert_eq!(server.status(&request(&signed, 6)), 200);
    let altered = signed.replace("/1", "/2");
    assert_eq!(server.status(&request(&altered, 7)), 401);
}

/// A cancel signed over its body, with the digest header a current client sends
/// or, as an older one does, without it.
fn signed_cancel(nonce: u8, send_digest: bool) -> String {
    signed_cancel_at(START_S, nonce, send_digest)
}

fn signed_cancel_at(at_s: u64, nonce: u8, send_digest: bool) -> String {
    let body = serde_json::json!({ "schema": barge_machine::CANCEL_SCHEMA }).to_string();
    let timestamp = at_s.to_string();
    let nonce = auth::hex(&[nonce; 16]);
    let path = "/v1/power/cancel";
    let signature = auth::sign(&KEY, "POST", path, &timestamp, &nonce, body.as_bytes()).unwrap();
    let digest = if send_digest {
        format!(
            "{}: {}\r\n",
            source_upload::SHA256_HEADER,
            auth::hex(&Sha256::digest(&body))
        )
    } else {
        String::new()
    };
    format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n{}: {timestamp}\r\n{}: {nonce}\r\n{}: {signature}\r\n{digest}\r\n{body}",
        body.len(),
        auth::TIMESTAMP,
        auth::NONCE,
        auth::SIGNATURE,
    )
}

#[test]
fn an_older_clients_body_is_read_unless_unsigned_bodies_are_refused() {
    let temp = TempDir::new("barged-exposure-older").unwrap();
    let admitting = Server::start(&temp, START_S);
    assert_eq!(admitting.status(&signed_cancel(1, false)), 200);
    drop(admitting);

    let temp = TempDir::new("barged-exposure-strict").unwrap();
    let strict = Server::configured(&temp, START_S, true);
    assert_eq!(strict.status(&signed_cancel(1, false)), 401);
    assert_eq!(strict.status(&signed_cancel(2, true)), 200);
    assert_eq!(strict.status(&signed_state(START_S, 3)), 200);
    // Refused before any of the body arrives, however good the headers look.
    let headers = format!(
        "{}: {START_S}\r\n{}: {}\r\n{}: {}\r\n",
        auth::TIMESTAMP,
        auth::NONCE,
        auth::hex(&[4; 16]),
        auth::SIGNATURE,
        auth::hex(&[5; 32]),
    );
    for path in [
        "/v1/power",
        "/v1/runs/start",
        "/v1/runs/have",
        "/v1/runs/upload",
        source_upload::PATH,
    ] {
        assert_eq!(strict.status(&announced(path, &headers)), 401, "{path}");
    }
}

#[test]
fn one_source_cannot_fill_the_pairing_queue() {
    let temp = TempDir::new("barged-exposure-pair").unwrap();
    let server = Server::start(&temp, START_S);
    let body = serde_json::json!({
        "schema": barge_machine::PAIR_REQUEST_SCHEMA,
        "client_name": "noisy",
        "public_key": "09".repeat(32),
    })
    .to_string();
    let request = format!(
        "POST /v1/pair HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    for _ in 0..4 {
        assert_eq!(server.status(&request), 202);
    }
    assert_eq!(server.status(&request), 409);
}

#[test]
fn a_request_from_before_a_restart_cannot_be_replayed() {
    let temp = TempDir::new("barged-exposure-replay").unwrap();
    let delivered = signed_state(START_S, 4);
    // Captured on the way and never delivered: one signed in the restart's own
    // second, one as far ahead as a clock may be.
    let same_second = signed_state(START_S, 5);
    let ahead = signed_state(START_S + 5, 6);
    let first = Server::start(&temp, START_S);
    assert_eq!(first.status(&delivered), 200);
    assert_eq!(first.status(&delivered), 401);
    drop(first);
    // Restarted within the same second, then a little later.
    for now in [START_S, START_S + 3] {
        let restarted = Server::start(&temp, now);
        for request in [&delivered, &same_second, &ahead] {
            assert_eq!(restarted.reply(request), None, "{now}");
        }
        // Still held once the clock reaches it, and a later one is taken.
        restarted.set_clock(now + 6);
        assert_eq!(restarted.reply(&ahead), None, "{now}");
        assert_eq!(restarted.status(&signed_state(now + 6, 7)), 200, "{now}");
    }
}

#[test]
fn a_request_signed_too_far_ahead_is_refused_naming_both_clocks() {
    let temp = TempDir::new("barged-exposure-skew").unwrap();
    let server = Server::start(&temp, START_S);
    assert_eq!(server.status(&signed_state(START_S + 5, 1)), 200);
    let signed_at = (START_S + 6).to_string();
    for request in [
        signed_state(START_S + 6, 2),
        signed_cancel_at(START_S + 6, 3, true),
        // An older client's body, verified once it is read.
        signed_cancel_at(START_S + 6, 4, false),
    ] {
        let reply = server.reply(&request).unwrap();
        assert!(reply.starts_with("HTTP/1.1 401"), "{reply}");
        assert!(reply.contains("clock_skew"), "{reply}");
        assert!(reply.contains(&signed_at), "{reply}");
        assert!(reply.contains(&START_S.to_string()), "{reply}");
        // A client holding a daemon pin shows only a signed refusal.
        assert!(is_signed(&request, &reply), "{reply}");
    }
}

/// Whether `reply` is signed as the answer to `request`.
fn is_signed(request: &str, reply: &str) -> bool {
    let header = |text: &str, name: &str| {
        text.split("\r\n")
            .filter_map(|line| line.split_once(": "))
            .find(|(found, _)| found.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.to_owned())
    };
    let status = reply.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = reply.split_once("\r\n\r\n").unwrap().1;
    let signature = header(request, auth::SIGNATURE).unwrap();
    header(reply, auth::RESPONSE_SIGNATURE).is_some_and(|tag| {
        auth::ResponseMac::new(&KEY, &signature).verify(status, "json/15", body.as_bytes(), &tag)
    })
}

#[test]
fn a_request_refused_for_being_ahead_is_never_taken_later() {
    let temp = TempDir::new("barged-exposure-early").unwrap();
    let early = signed_state(START_S + 30, 1);
    let older = signed_cancel_at(START_S + 30, 2, false);
    let server = Server::start(&temp, START_S);
    assert_eq!(server.status(&early), 401);
    assert_eq!(server.status(&older), 401);
    server.set_clock(START_S + 30);
    assert_eq!(server.reply(&early), None);
    // An older client's body is read before it can be turned away.
    assert_eq!(server.reply(&older), None);
    drop(server);
    let restarted = Server::start(&temp, START_S + 20);
    restarted.set_clock(START_S + 30);
    assert_eq!(restarted.reply(&early), None);
    assert_eq!(restarted.reply(&older), None);
}

#[test]
fn a_refusal_that_could_not_be_recorded_holds_after_a_restart() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new("barged-exposure-unwritable").unwrap();
    let set = |mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(temp.child("state"), permissions).unwrap();
    };
    let early = signed_state(START_S + 30, 1);
    let first = Server::start(&temp, START_S);
    assert_eq!(first.status(&signed_state(START_S, 2)), 200);
    // The old record can be neither rewritten nor removed.
    set(0o500);
    assert_eq!(first.status(&early), 401);
    drop(first);
    set(0o700);
    let restarted = Server::start(&temp, START_S + 20);
    restarted.set_clock(START_S + 30);
    assert_eq!(restarted.reply(&early), None);
}

/// Four older clients' `have`s with their bodies held back. Returns the three
/// whose handlers are reading, known by the fourth finding no slot.
fn held_haves(server: &Server) -> Vec<TcpStream> {
    let mut open: Vec<TcpStream> = (1..=4)
        .map(|nonce| {
            let timestamp = START_S.to_string();
            let nonce = auth::hex(&[nonce; 16]);
            let path = "/v1/runs/have";
            let signature = auth::sign(&KEY, "POST", path, &timestamp, &nonce, b"{}").unwrap();
            let head = format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n{}: {timestamp}\r\n{}: {nonce}\r\n{}: {signature}\r\n\r\n",
                auth::TIMESTAMP,
                auth::NONCE,
                auth::SIGNATURE,
            );
            let mut stream = TcpStream::connect(server.address).unwrap();
            stream.write_all(head.as_bytes()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            stream
        })
        .collect();
    for _ in 0..500 {
        if let Some(index) = open
            .iter()
            .position(|stream| stream.peek(&mut [0]).is_ok_and(|count| count > 0))
        {
            open.remove(index);
            return open;
        }
    }
    panic!("no request was turned away");
}

#[test]
fn shutdown_ends_uploads_still_sending_before_the_record_is_trusted() {
    use std::os::unix::fs::PermissionsExt;
    let runs = serde_json::json!({
        "runs": { "enabled": true, "mode": "workstation", "volume": "none" }
    });
    for unwritable in [false, true] {
        let temp = TempDir::new("barged-exposure-drain").unwrap();
        let set = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(temp.child("state"), permissions).unwrap();
        };
        let server = Server::with(&temp, START_S, &runs);
        assert_eq!(server.status(&signed_state(START_S, 9)), 200);
        let held = held_haves(&server);
        if unwritable {
            set(0o500);
        }
        drop(server);
        // Each handler had answered by the time serving ended.
        for mut stream in held {
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        }
        set(0o700);
        let restarted = Server::start(&temp, START_S + 20);
        restarted.set_clock(START_S + 30);
        let later = signed_state(START_S + 30, 10);
        if unwritable {
            assert_eq!(restarted.reply(&later), None);
        } else {
            assert_eq!(restarted.status(&later), 200);
        }
    }
}

#[test]
fn a_client_with_a_fast_clock_is_told_so_in_a_signed_refusal() {
    let temp = TempDir::new("barged-exposure-client-skew").unwrap();
    let now_s = barged::SystemClock.now_unix_ms() / 1000;
    let server = Server::start(&temp, now_s - 60);
    server.set_clock(now_s);
    let client = DaemonClient::at(format!("http://{}", server.address)).with_key(KEY.to_vec());
    // A signed reply first: from here the client accepts no unsigned one.
    client.state_with_runs_and_power().unwrap();
    server.set_clock(now_s - 30);
    let error = client.state_with_runs_and_power().unwrap_err();
    assert!(error.message().contains("clock skew"), "{error}");
}
