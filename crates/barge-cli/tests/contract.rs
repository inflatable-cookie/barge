//! The CLI's JSON contract: every document a command prints is held to
//! `docs/knowledge/contracts/consumption.md`, nested shapes included.
//!
//! The document is the contract. This test parses it (through
//! [`support::Contract`]) and refuses a document whose fields, field types or
//! nested shapes disagree, so the doc and the output cannot drift. Every
//! fixture is a temporary directory; the registered mount is a folder inside
//! it, so nothing touches a real drive.

// An integration test target is its own crate, and its helpers are not inside a
// `#[test]` function, where `clippy.toml` grants the exception. Tests may
// unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;

use support::{
    parse_document, register_machine, run_with_stdin, stderr, stdout, stub_daemon_routes,
    stub_paired_daemon_routes, Contract, Fixture,
};

use serde_json::{json, Value};

#[test]
fn machine_presence_allow_and_auto() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon_routes(vec![
        (
            "/v1/presence/allow",
            200,
            r#"{"schema":"barge.presence-result/1","until_unix_ms":1800042}"#,
        ),
        (
            "/v1/presence/auto",
            200,
            r#"{"schema":"barge.presence-result/1","until_unix_ms":null}"#,
        ),
        (
            "/v1/state",
            200,
            r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"mid-1","load":{"user_active":false,"user_active_source":"idle_monitor","presence_override":true,"presence_override_expires_at_unix_ms":1800042}}"#,
        ),
    ]);
    register_machine(&fixture, port);
    let allowed = fixture.json(&["machine", "presence", "allow", "pc"]);
    assert_eq!(
        parse_document(&allowed),
        json!({
            "schema": "barge.machine-presence/1",
            "data": {"machine_name": "pc", "until_unix_ms": 1_800_042}
        })
    );
    let args = ["machine", "presence", "allow", "pc", "--ttl"];
    for ttl in ["2m", "90"] {
        let output = fixture.run(&[args.as_slice(), &[ttl]].concat());
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(stdout(&output).starts_with("runs allowed while active on pc until "));
    }
    for ttl in ["0", "86401s", "18446744073709551615m"] {
        let output = fixture.run(&[args.as_slice(), &[ttl]].concat());
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(stderr(&output).contains("--ttl must be 60-86400 seconds"));
    }
    let status = fixture.run(&["machine", "status", "pc"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let output = stdout(&status);
    assert!(output.contains("runs allowed while active until "));
    assert!(!output.contains("user idle"));
    let status = parse_document(&fixture.json(&["machine", "status", "pc"]));
    assert_eq!(
        status["data"]["machine_state"]["load"]["presence_override"],
        true
    );
    let canonical = fixture.json(&["machine", "presence", "allow-runs", "pc", "--for", "0h"]);
    assert_eq!(canonical.status.code(), Some(2));
    let canonical = fixture.json(&["machine", "presence", "allow-runs", "pc", "--for", "1h"]);
    let legacy = fixture.json(&["machine", "presence", "allow", "pc", "--ttl", "3600"]);
    assert_eq!(parse_document(&canonical), parse_document(&legacy));

    let auto = fixture.json(&["machine", "presence", "auto", "pc"]);
    assert_eq!(
        parse_document(&auto),
        json!({
            "schema": "barge.machine-presence/1",
            "data": {"machine_name": "pc", "until_unix_ms": null}
        })
    );
    let auto = fixture.run(&["machine", "presence", "auto", "pc"]);
    assert!(auto.status.success(), "{}", stderr(&auto));
    assert_eq!(stdout(&auto).trim(), "automatic presence restored on pc");

    let requests = requests.lock().unwrap();
    let bodies = |path: &str| {
        let prefix = format!("POST {path} ");
        requests
            .iter()
            .filter(|request| request.starts_with(&prefix))
            .map(|request| {
                serde_json::from_str::<Value>(request.split_once("\r\n\r\n").unwrap().1).unwrap()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        bodies("/v1/presence/allow"),
        [
            json!({"ttl_s": 1800}),
            json!({"ttl_s": 120}),
            json!({"ttl_s": 90}),
            json!({"ttl_s": 3600}),
            json!({"ttl_s": 3600}),
        ]
    );
    assert_eq!(bodies("/v1/presence/auto"), [json!({}), json!({})]);
}

#[test]
fn storage_aliases_write_the_same_records() {
    let fixture = Fixture::new();
    let volume = |verb| {
        parse_document(&fixture.json(&[
            "volume",
            verb,
            "--name",
            "Builds",
            "--mount",
            fixture.mount(),
        ]))
    };
    let area = |verb| {
        parse_document(&fixture.json(&[
            "area",
            verb,
            "--namespace",
            "tool",
            "--name",
            "cache",
            "--volume",
            "Builds",
        ]))
    };
    assert_eq!(volume("register"), volume("add"));
    assert_eq!(area("declare"), area("add"));
}

#[test]
fn gateway_aliases_share_argument_validation() {
    let fixture = Fixture::new();
    for (old, new, args) in [
        ("serve", "start", &["--invalid"][..]),
        ("down", "stop", &["unexpected"][..]),
        ("register", "add", &["app.test"][..]),
        ("unregister", "remove", &["app.test"][..]),
    ] {
        let run = |verb| fixture.run(&[&["gateway", verb][..], args].concat());
        let legacy = run(old);
        let canonical = run(new);
        assert_eq!(legacy.status.code(), Some(2));
        assert_eq!(legacy.status, canonical.status);
        assert_eq!(legacy.stderr, canonical.stderr);
        assert!(legacy.stdout.is_empty());
    }
}

#[test]
fn machine_ids_and_names_address_the_same_operator_hold() {
    let fixture = Fixture::new();
    let registry = barge_machine::Registry::open(&fixture.state).unwrap();
    let machine = barge_machine::Machine::new("pc", "pc.local", "00:11:22:33:44:ff")
        .unwrap()
        .with_id(Some("mid-1".to_owned()));
    registry.add(machine).unwrap();

    for (hold, release) in [("pc", "mid-1"), ("mid-1", "pc")] {
        let held = parse_document(&fixture.json(&["machine", "hold", hold]));
        assert_eq!(held["data"]["machine_id"], hold);
        let status = parse_document(&fixture.json(&["run", "status"]));
        assert_eq!(
            status["data"]["machine_holds"],
            json!([{"machine":"pc","reason":null}])
        );

        let released = parse_document(&fixture.json(&["machine", "release", release]));
        assert_eq!(released["data"]["machine_id"], release);
        let status = parse_document(&fixture.json(&["run", "status"]));
        assert_eq!(status["data"]["machine_holds"], json!([]));
    }

    let barge = barge::Barge::open_with(
        &fixture.state,
        barge::os::platform(),
        std::sync::Arc::new(barge::clock::SystemClock::new()),
    )
    .unwrap();

    // Seed the literal keys older clients could leave behind.
    for (key, release) in [("mid-1", "pc"), ("pc", "mid-1")] {
        barge.machine_hold(key, None).unwrap();
        parse_document(&fixture.json(&["machine", "release", release]));
        let status = parse_document(&fixture.json(&["run", "status"]));
        assert_eq!(status["data"]["machine_holds"], json!([]));
    }
    for key in ["pc", "mid-1"] {
        barge.machine_hold(key, None).unwrap();
    }
    parse_document(&fixture.json(&["machine", "release", "pc"]));
    let status = parse_document(&fixture.json(&["run", "status"]));
    assert_eq!(status["data"]["machine_holds"], json!([]));

    // A registered name owns its key even when another machine has that ID.
    let other = barge_machine::Machine::new("mid-1", "other.local", "00:11:22:33:44:ee").unwrap();
    registry.add(other).unwrap();
    barge.machine_hold("mid-1", None).unwrap();
    barge.machine_hold("pc", None).unwrap();
    parse_document(&fixture.json(&["machine", "release", "pc"]));
    let status = parse_document(&fixture.json(&["run", "status"]));
    assert_eq!(
        status["data"]["machine_holds"],
        json!([{"machine":"mid-1","reason":null}])
    );
}

fn check_pair_decision_documents() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon_routes(vec![
        (
            "/v1/pair/pending",
            200,
            r#"{"schema":"barge.pair-pending/1","requests":[{"request_id":"req-1","client_name":"Deck","code":"123456","created_at_unix_ms":42,"expires_at_unix_ms":10000}]}"#,
        ),
        (
            "/v1/pair/req-1/approve",
            200,
            r#"{"schema":"barge.pair-approved/1","request_id":"req-1","client":{"id":"cid-deck","name":"Deck","paired_at_unix_ms":42}}"#,
        ),
        (
            "/v1/pair/req-2/deny",
            200,
            r#"{"schema":"barge.pair-denied/1","request_id":"req-2"}"#,
        ),
    ]);
    register_machine(&fixture, port);
    barge_machine::Registry::open(&fixture.state)
        .unwrap()
        .pair_client("pc", "approver", &[7; 32])
        .unwrap();

    let cancelled = run_with_stdin(&fixture, &["machine", "approve", "pc"], "\n");
    assert_eq!(cancelled.status.code(), Some(1), "{}", stderr(&cancelled));
    assert!(stderr(&cancelled).contains("123456"));
    assert_eq!(requests.lock().unwrap().len(), 1);

    let approved = run_with_stdin(&fixture, &["machine", "approve", "pc", "--json"], "req-1\n");
    assert!(approved.status.success(), "{}", stderr(&approved));
    assert_eq!(
        parse_document(&approved)["data"],
        json!({
            "machine_name": "pc", "request_id": "req-1", "decision": "approved",
        })
    );
    let denied = fixture.json(&["machine", "deny", "pc", "req-2"]);
    assert_eq!(
        parse_document(&denied)["data"],
        json!({
            "machine_name": "pc", "request_id": "req-2", "decision": "denied",
        })
    );
    let requests = requests.lock().unwrap();
    assert!(requests[2].starts_with("POST /v1/pair/req-1/approve "));
    assert!(requests[3].starts_with("POST /v1/pair/req-2/deny "));
    for request in requests.iter() {
        assert!(request
            .to_ascii_lowercase()
            .contains("x-barge-client-id: approver"));
        assert!(request.to_ascii_lowercase().contains("x-barge-signature:"));
    }
}

/// `barge volume add` plus the layout and folders the rest needs.
fn fixture() -> Fixture {
    let fixture = Fixture::new();
    let registered = fixture.json(&[
        "volume",
        "register",
        "--name",
        "Builds",
        "--mount",
        fixture.mount(),
        "--reserve",
        "20GiB",
    ]);
    assert!(registered.status.success(), "{}", stderr(&registered));
    parse_document(&registered);

    for (class, path) in [
        ("scratch", "scratch"),
        ("caches", "caches"),
        ("archives", "archives"),
    ] {
        let set = fixture.json(&["layout", "set", class, "--volume", "Builds", "--path", path]);
        assert!(set.status.success(), "{}", stderr(&set));
        if class == "caches" {
            parse_document(&set);
        }
    }
    std::fs::create_dir_all(fixture.mount.join("caches/cargo/registry")).unwrap();
    std::fs::create_dir_all(fixture.mount.join("archives")).unwrap();
    fixture
}

/// `barge run output` fetches a collected output from a loopback daemon and
/// writes it once it matches the size and digest the daemon recorded.
fn check_run_output_document() {
    const PAYLOAD: &[u8] = b"collected payload";
    // The SHA-256 of `PAYLOAD`, computed outside this code.
    const DIGEST: &str = "sha256:da0592228c0c0233ed8d484aefdc8b64803d2d9a97235dbc7314938b8a50dd77";
    let fixture = Fixture::new();
    let result = json!({
        "schema": "barge.run-finish/1",
        "request_id": "run-1",
        "result": {
            "machine": "pc",
            "platform": {"os": "linux", "arch": "x86_64"},
            "repo": "https://example.test/project.git",
            "base": "base",
            "patch_digest": null,
            "tree": "tree",
            "toolchain": null,
            "command": ["make"],
            "started_ms": 1,
            "finished_ms": 2,
            "waking_ms": null,
            "outcome": {"kind": "exited", "code": 0},
            "log": {"digest": DIGEST, "location": "/v1/runs/logs/run-1"},
            "area": null,
            "outputs": [
                {"path": "app.bin", "status": "collected", "bytes": PAYLOAD.len(), "sha256": DIGEST}
            ]
        }
    })
    .to_string();
    let port = serve_run_daemon(vec![
        (
            "/v1/runs/run-1/result".to_string(),
            result.into_bytes(),
            vec![],
        ),
        (
            "/v1/runs/outputs/run-1/0".to_string(),
            PAYLOAD.to_vec(),
            vec![("x-barge-output-sha256".to_string(), DIGEST.to_string())],
        ),
    ]);
    register_machine(&fixture, port);

    let reference = json!({"digest": DIGEST, "location": "barge://pc/v1/runs/logs/run-1"});
    let dest = fixture.home.join("app.bin");
    let output = fixture.run(&[
        "run",
        "output",
        "--json",
        reference.to_string().as_str(),
        "app.bin",
        dest.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let document = parse_document(&output);
    assert_eq!(document["schema"], "barge.run-output/1");
    assert_eq!(document["data"]["path"], "app.bin");
    assert_eq!(document["data"]["bytes"], PAYLOAD.len());
    assert_eq!(document["data"]["sha256"], DIGEST);
    assert_eq!(fs::read(&dest).unwrap(), PAYLOAD);
}

fn check_service_forward_document() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    register_machine(&fixture, listener.local_addr().unwrap().port());
    let daemon = thread::spawn(move || {
        for phase in ["running", "finished"] {
            let (mut stream, _) = listener.accept().unwrap();
            let request = support::read_http_request(&mut stream).unwrap();
            assert!(request.starts_with(b"GET /v1/services/svc HTTP/1.1\r\n"));
            let body = json!({
                "schema": "barge.service-status/1",
                "id": "svc",
                "phase": phase,
                "lease_until_unix_ms": 60000,
                "active_tunnels": 0,
                "ports": [{"name": "http", "port": 4173, "address": "127.0.0.1:30000"}],
            });
            let body = body.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let refused = fixture.json(&["service", "forward", "pc", "svc", "--local", "0.0.0.0:0"]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    let output = fixture.json(&["service", "forward", "pc", "svc", "--no-names"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("svc: service is Finished"));
    let receipt = parse_document(&output);
    assert_eq!(receipt["schema"], "barge.service-forward/1");
    assert_eq!(receipt["data"]["service"], "svc");
    let bindings = receipt["data"]["forwards"].as_array().unwrap();
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0]["port"], "http");
    let address: std::net::SocketAddrV4 = bindings[0]["local_address"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(*address.ip(), std::net::Ipv4Addr::LOCALHOST);
    assert_ne!(address.port(), 0);
    daemon.join().unwrap();

    // Also verify the documented contract accepts `url` on `forwarded-port`.
    let with_url = json!({
        "schema": "barge.service-forward/1",
        "data": {
            "service": "svc",
            "forwards": [{
                "port": "http",
                "local_address": "127.0.0.1:30001",
                "url": "https://app.pc.test"
            }]
        }
    });
    support::contract().check(&with_url);
}

/// One route of [`serve_run_daemon`]: an exact request target, the body it
/// answers with, and any extra response headers.
type Route = (String, Vec<u8>, Vec<(String, String)>);

/// A loopback `barged` that answers each exact request target with a body and
/// extra headers. Its `Content-Length` is the body's length.
fn serve_run_daemon(routes: Vec<Route>) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let target = request_line.split_whitespace().nth(1).unwrap_or("/");
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
            }
            let (status, body, extra) = match routes.iter().find(|(path, _, _)| path == target) {
                Some((_, body, extra)) => (200, body.clone(), extra.clone()),
                None => (404, b"{}".to_vec(), vec![]),
            };
            let mut head = format!("HTTP/1.1 {status} X\r\n");
            for (name, value) in &extra {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str(&format!(
                "content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            ));
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    port
}

fn check_run_resolution_documents() {
    let fixture = Fixture::new();
    let mut request = json!({
        "platform": "any",
        "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
        "command": ["not-run"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "local_allowed",
        "owner": {"checkout": fixture.home}
    });
    let check = |request: &Value, expected: Value| {
        let output = run_with_stdin(
            &fixture,
            &["run", "resolve", "--json"],
            &request.to_string(),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let document = parse_document(&output);
        assert_eq!(document["schema"], "barge.run-resolution/1");
        let resolution = &document["data"]["resolution"];
        assert!(
            resolution["why"]
                .as_str()
                .is_some_and(|why| !why.is_empty()),
            "expected non-empty why in {resolution}"
        );
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&resolution[key], value, "field {key} in {resolution}");
        }
    };
    check(&request, json!({ "kind": "local_native" }));

    let os = if cfg!(target_os = "linux") {
        "macos"
    } else {
        "linux"
    };
    request["platform"] = json!({ "os": os });
    fs::write(
        fixture.state.join("run-targets.json"),
        json!({"local_container": [{"profile": "preview", "platforms": [format!("{os}-any")]}]})
            .to_string(),
    )
    .unwrap();
    fs::write(
        fixture.state.join("container-profiles.json"),
        r#"{"profiles":[{"name":"preview","max":0}]}"#,
    )
    .unwrap();
    check(
        &request,
        json!({ "kind": "local_container", "profile": "preview" }),
    );

    request["fallback"] = json!("remote_only");
    check(
        &request,
        json!({ "kind": "denied", "reason": {"kind": "fallback_forbidden"} }),
    );
    assert!(!fixture.state.join("areas").exists());
    assert!(!fixture.state.join("lock").exists());
    assert!(!fixture.state.join("container-leases").exists());

    request["needs"] = json!({"display": true});
    check(
        &request,
        json!({"kind":"denied", "reason":{"kind":"no_display_available", "detail":"no_display_target"}}),
    );
    request["needs"] = json!({});
    check_remote_run_documents(&fixture, &request, os, &check);
}

fn check_platform_flag_carries_needs() {
    let fixture = Fixture::new();
    let request = json!({
        "platform": "any",
        "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
        "command": ["not-run"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "local_allowed",
        "owner": {"checkout": fixture.home}
    });
    // The need rides on the flag. No display target is declared, so it is denied.
    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--platform=any+display"],
        &request.to_string(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let resolution = &parse_document(&output)["data"]["resolution"];
    assert_eq!(resolution["kind"], "denied", "{resolution}");
    assert_eq!(
        resolution["reason"]["detail"], "no_display_target",
        "{resolution}"
    );

    // A misspelt need is a usage error that names the bad part.
    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--platform=any+dispaly"],
        &request.to_string(),
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains(r#"unknown need \"dispaly\""#),
        "{}",
        stderr(&output)
    );
}

fn run_platform_flag_resolves_a_display_target() {
    let fixture = Fixture::new();
    // A remote display target and no host display. The console lock never decides the
    // outcome, and an unknown live state is not filtered for display runs.
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    fs::write(
        fixture.state.join("run-targets.json"),
        json!({"remote": [{"machine": "display-vm", "platform": platform, "max": 1, "capabilities": {"display": true}}]}).to_string(),
    )
    .unwrap();
    let request = json!({
        "platform": "any",
        "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
        "command": ["not-run"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "local_allowed",
        "owner": {"checkout": fixture.home}
    });

    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--platform=any+display"],
        &request.to_string(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let resolution = parse_document(&output)["data"]["resolution"].clone();
    assert_eq!(resolution["kind"], "remote", "{resolution}");
    assert_eq!(resolution["machine"], "display-vm", "{resolution}");

    // `local` considers only the host display, so the remote target is not used.
    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--platform=local+display"],
        &request.to_string(),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let resolution = parse_document(&output)["data"]["resolution"].clone();
    assert_eq!(resolution["kind"], "denied", "{resolution}");
    assert_eq!(
        resolution["reason"]["detail"], "no_display_target",
        "{resolution}"
    );
}

fn check_run_targets_document() {
    let fixture = Fixture::new();
    let absent = fixture.json(&["run", "targets"]);
    assert!(absent.status.success(), "{}", stderr(&absent));
    let absent_document = parse_document(&absent);
    assert_eq!(absent_document["schema"], "barge.run-targets/1");
    assert!(absent_document["data"]["targets"].is_null());

    fs::write(
        fixture.state.join("run-targets.json"),
        json!({
            "host": {"display": true},
            "remote": [
                {"machine": "future", "platform": "linux-x86_64", "max": 1, "future_field": true},
                {"machine": "build-pc", "platform": "linux-x86_64", "max": 2,
                 "display_only": true, "git_relay": true,
                 "capabilities": {"cores": 16, "memory_gib": 30, "gpu": true,
                                  "vram_gib": 8, "display": true}}
            ],
            "local_container": [
                {"profile": "future-container", "platforms": ["linux-any"], "future_policy": true},
                {"profile": "apple-container", "platforms": ["linux-any", "darwin-arm64"]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let output = fixture.json(&["run", "targets"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let document = parse_document(&output);
    assert_eq!(document["schema"], "barge.run-targets/1");
    let targets = &document["data"]["targets"];
    assert!(targets["host_display"].as_bool().unwrap());
    assert_eq!(targets["remote"].as_array().unwrap().len(), 1);
    assert_eq!(
        targets["remote"][0],
        json!({
            "machine": "build-pc",
            "platform": "linux-x86_64",
            "max": 2,
            "display_only": true,
            "git_relay_enabled": true,
            "capabilities": {
                "cores": 16,
                "memory_gib": 30,
                "gpu": true,
                "vram_gib": 8,
                "display": true
            }
        })
    );
    assert_eq!(
        targets["skipped_remote"][0],
        json!({
            "machine": "future",
            "note": "run-targets field \"future_field\" needs a newer Barge"
        })
    );
    assert_eq!(targets["local_container"].as_array().unwrap().len(), 1);
    assert_eq!(
        targets["local_container"][0],
        json!({"name": "apple-container", "platforms": ["linux-any", "darwin-arm64"]})
    );
}

fn check_remote_run_documents(
    fixture: &Fixture,
    request: &Value,
    os: &str,
    check: &dyn Fn(&Value, Value),
) {
    use std::sync::Arc;

    use barge::run::{Resolution, RunRequest};
    use barge::{Barge, FakeOs, ManualClock};

    fs::write(
        fixture.state.join("run-targets.json"),
        json!({"remote": [{"machine":"build-pc","platform":format!("{os}-x86_64"),"max":1}]})
            .to_string(),
    )
    .unwrap();
    check(request, json!({"kind":"remote","machine":"build-pc"}));
    assert!(!fixture.state.join("machine-leases.json").exists());
    let status = || parse_document(&fixture.json(&["run", "status"]));
    assert_eq!(
        status(),
        json!({"schema":"barge.run-status/1","data":{"machine_leases":[],"machine_holds":[]}})
    );
    assert!(!fixture.state.join("lock").exists());

    let remote = run_with_stdin(fixture, &["run", "remote", "--json"], &request.to_string());
    assert!(remote.status.success(), "{}", stderr(&remote));
    let document = parse_document(&remote);
    assert_eq!(document["schema"], "barge.run-result/1");
    let result = &document["data"]["result"];
    assert_eq!(result["machine"], "build-pc");
    assert_eq!(result["outcome"]["kind"], "infrastructure");
    assert_eq!(result["outcome"]["stage"], "connecting");
    assert!(result["waking_ms"].is_null());
    assert_eq!(status()["data"]["machine_leases"], json!([]));

    let barge = Barge::open_with(
        &fixture.state,
        Arc::new(FakeOs::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    let requested: RunRequest = serde_json::from_value(request.clone()).unwrap();
    let resolution = barge.run_resolve(&requested, None, &mut |_| {}).unwrap();
    let Resolution::Remote { lease, .. } = resolution else {
        panic!("expected a machine lease, got {resolution:?}");
    };
    check(
        request,
        json!({"kind":"denied","reason":{"kind":"machines_full"}}),
    );
    let held =
        parse_document(&fixture.json(&["machine", "hold", "build-pc", "--reason", "gaming"]));
    assert_eq!(
        held,
        json!({"schema":"barge.machine-held/1","data":{"machine_id":"build-pc","reason":"gaming"}})
    );
    check(
        request,
        json!({"kind":"denied","reason":{"kind":"machines_held"}}),
    );
    let active = status();
    assert_eq!(
        active["data"]["machine_leases"],
        json!([{
            "id":lease.id(),"machine":"build-pc","slot":0,"repo":requested.source.repo,
            "owner":request["owner"],"ended":null
        }])
    );
    let lease_id = lease.id().to_owned();
    drop(lease);
    assert_eq!(
        status()["data"]["machine_leases"][0]["ended"],
        "hold_released"
    );
    let returned = parse_document(&fixture.json(&["run", "return", &lease_id]));
    assert_eq!(
        returned,
        json!({"schema":"barge.run-return/1","data":{"id":lease_id}})
    );
    assert!(stdout(&fixture.run(&["run", "return", &lease_id])).contains("returned machine lease"));
    assert!(stdout(&fixture.run(&["run", "--help"])).contains("return"));
    assert_eq!(
        active["data"]["machine_holds"],
        json!([{"machine":"build-pc","reason":"gaming"}])
    );
    let released = parse_document(&fixture.json(&["machine", "release", "build-pc"]));
    assert_eq!(
        released,
        json!({"schema":"barge.machine-released/1","data":{"machine_id":"build-pc"}})
    );
    assert_eq!(status()["data"]["machine_holds"], json!([]));

    // With `cwd` set on the request, run status shows `cwd` in both JSON and human output.
    let mut cwd_request = requested.clone();
    cwd_request.cwd = Some("crates/app".to_owned());
    let Resolution::Remote {
        lease: cwd_lease, ..
    } = barge.run_resolve(&cwd_request, None, &mut |_| {}).unwrap()
    else {
        panic!("expected a machine lease for cwd request");
    };
    let cwd_lease_id = cwd_lease.id().to_owned();
    let cwd_status = status();
    let cwd_entry = cwd_status["data"]["machine_leases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == cwd_lease_id)
        .expect("cwd lease in status");
    assert_eq!(cwd_entry["cwd"], "crates/app");
    let human_status = fixture.run(&["run", "status"]);
    assert!(human_status.status.success(), "{}", stderr(&human_status));
    assert!(
        stdout(&human_status).contains("crates/app"),
        "expected cwd in human status: {}",
        stdout(&human_status)
    );
    drop(cwd_lease);
    barge.machine_return(&cwd_lease_id).unwrap();
}

#[test]
fn run_resolve_rejects_malformed_stdin_as_usage() {
    let fixture = Fixture::new();
    let output = run_with_stdin(&fixture, &["run", "resolve", "--json"], "not JSON");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["schema"], "barge.error/1");
    assert_eq!(error["error"]["kind"], "usage");
}

#[test]
fn run_log_rejects_bad_references_as_usage() {
    let fixture = Fixture::new();
    let invalid_location = json!({
        "location": "barge://pc/v1/runs/logs/../id",
        "digest": format!("sha256:{}", "0".repeat(64)),
    })
    .to_string();
    for (reference, message) in [
        ("not JSON", "invalid log reference JSON"),
        (&invalid_location, "log ID must be"),
    ] {
        let output = fixture.run(&["run", "log", reference]);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(stderr(&output).contains(message));
    }
}

#[test]
fn every_documented_success_document_matches_its_commands_output() {
    let fixture = fixture();
    let contract = Contract::load();

    parse_document(&fixture.json(&["--version"]));
    check_pair_decision_documents();
    check_ram_volume_documents();

    // Storage: status, usage, maintenance, volumes, areas, roots, pruning and scratch.
    parse_document(&fixture.json(&["status"]));
    parse_document(&fixture.json(&["usage"]));
    parse_document(&fixture.json(&["maintain", "--dry-run"]));
    parse_document(&fixture.json(&["maintain", "install", "--dry-run"]));
    parse_document(&fixture.json(&["volume", "list"]));
    parse_document(&fixture.json(&["volume", "status", "Builds"]));

    // A volume added, then forgotten: every documented volume document.
    let spare = fixture.temp.folder("spare-mount").unwrap();
    let spare = spare.to_str().unwrap().to_owned();
    let added = fixture.json(&[
        "volume",
        "add-ram",
        "--name",
        "Spare",
        "--size",
        "64MiB",
        "--reserve",
        "16MiB",
        "--mount",
        &spare,
    ]);
    assert!(added.status.success(), "{}", stderr(&added));
    parse_document(&added);
    let removed = fixture.json(&["volume", "remove", "Spare"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    let removed = parse_document(&removed);
    assert_eq!(removed["data"]["volume_name"], "Spare");
    assert_eq!(removed["data"]["ejected"], false);
    assert_eq!(removed["data"]["forgotten_areas"], serde_json::json!([]));

    let fallback = fixture.temp.folder("internal-pool").unwrap();
    let absent = format!("fallback:{}", fallback.display());
    let declared = fixture.json(&[
        "area",
        "declare",
        "--namespace",
        "oxide",
        "--name",
        "pool",
        "--volume",
        "Builds",
        "--folder",
        "caches/pool",
        "--absent",
        &absent,
    ]);
    assert!(declared.status.success(), "{}", stderr(&declared));
    parse_document(&declared);
    parse_document(&fixture.json(&["area", "list", "--volume", "Builds"]));

    let mut roots = Vec::new();
    for label in ["keep", "doomed", "run"] {
        let ttl = if label == "run" { "3600" } else { "0" };
        let created = fixture.json(&[
            "scratch",
            "new",
            "--volume",
            "Builds",
            "--project",
            "tests",
            "--label",
            label,
            "--ttl",
            ttl,
        ]);
        assert!(created.status.success(), "{}", stderr(&created));
        let document = parse_document(&created);
        roots.push(
            document["data"]["root"]["id"]
                .as_str()
                .expect("a root id")
                .to_string(),
        );
    }
    let (keep, _, run) = (roots[0].clone(), roots[1].clone(), roots[2].clone());

    parse_document(&fixture.json(&["root", "list", "scratch/tests", "--bytes"]));
    parse_document(&fixture.json(&[
        "root",
        "pin",
        "scratch/tests",
        &keep,
        "--reason",
        "pinned for the contract",
    ]));
    parse_document(&fixture.json(&["root", "evict", "scratch/tests", &run]));
    // One expired root is deleted and one is pinned, so both arrays are filled.
    let swept = fixture.json(&["scratch", "sweep", "--volume", "Builds"]);
    assert!(swept.status.success(), "{}", stderr(&swept));
    let document = parse_document(&swept);
    assert!(
        !document["data"]["sweep"]["deleted"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the sweep deleted the expired root: {document}"
    );
    assert!(
        !document["data"]["sweep"]["kept"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the sweep kept the pinned root: {document}"
    );

    parse_document(&fixture.json(&["root", "unpin", "scratch/tests", &keep]));
    parse_document(&fixture.json(&["prune", "--volume", "Builds", "--dry-run"]));
    parse_document(&fixture.json(&["layout", "show"]));
    parse_document(&fixture.json(&["path", "caches"]));
    parse_document(&fixture.json(&["survey", "Builds", "--no-bytes"]));

    // Bindings: plan, apply, adopt and list.
    let home = fixture.home.clone();
    let link = home.join("registry");
    let link_text = link.to_str().unwrap().to_string();
    let destination = fixture.mount.join("caches/cargo/registry");
    let destination_text = destination.to_str().unwrap().to_string();
    let plan = fixture.json(&[
        "bind",
        "plan",
        "--consumer",
        "cargo-registry",
        "--class",
        "caches",
        "--link",
        &link_text,
        "--to",
        &destination_text,
    ]);
    assert!(plan.status.success(), "{}", stderr(&plan));
    parse_document(&plan);
    let plan_path = home.join("plan.json");
    std::fs::write(&plan_path, &plan.stdout).unwrap();
    let plan_text = plan_path.to_str().unwrap();
    let applied = fixture.json(&["bind", "apply", "--plan", plan_text]);
    assert!(applied.status.success(), "{}", stderr(&applied));
    parse_document(&applied);
    parse_document(&fixture.json(&["bind", "list"]));
    // `adopt` records another consumer's existing link: the same document type,
    // and a prior that is a link rather than absent.
    let adopted_link = home.join("git");
    std::os::unix::fs::symlink(&destination, &adopted_link).unwrap();
    let adopted = fixture.json(&[
        "bind",
        "adopt",
        "--consumer",
        "cargo-git",
        "--class",
        "caches",
        "--link",
        adopted_link.to_str().unwrap(),
        "--to",
        &destination_text,
    ]);
    assert!(adopted.status.success(), "{}", stderr(&adopted));
    parse_document(&adopted);

    // Doctor, retired workflow check/remove, scratch defaults, and skill documents.
    parse_document(&fixture.json(&["doctor"]));
    let repo = fixture.temp.folder("repo").unwrap();
    let repo_text = repo.to_str().unwrap();
    parse_document(&fixture.json(&["init", "--path", repo_text]));
    parse_document(&fixture.json(&["init", "--check", "--path", repo_text]));
    parse_document(&fixture.json(&["init", "--remove", "--path", repo_text]));
    parse_document(&fixture.json(&["scratch", "defaults", "--volume", "Builds", "--ttl", "12h"]));
    let missing_skill_check = fixture.json(&["skill", "install", "--check"]);
    assert_eq!(missing_skill_check.status.code(), Some(1));
    parse_document(&missing_skill_check);
    parse_document(&fixture.json(&["skill", "install"]));
    let ok_skill_check = fixture.json(&["skill", "install", "--check"]);
    assert_eq!(ok_skill_check.status.code(), Some(0));
    parse_document(&ok_skill_check);
    parse_document(&fixture.json(&["skill", "uninstall"]));

    // The machine documents, against a loopback daemon.
    let (port, _requests) = stub_paired_daemon_routes(vec![
        (
            "/v1/pair/req-1",
            200,
            r#"{"schema":"barge.pair-status/1","request_id":"req-1","status":"approved","client_id":"cid-1"}"#,
        ),
        (
            "/v1/clients/cid-1",
            200,
            r#"{"schema":"barge.client-revoked/1","client_id":"cid-1"}"#,
        ),
        (
            "/v1/clients",
            200,
            r#"{"schema":"barge.clients/1","clients":[{"id":"cid-1","name":"MacBook","paired_at_unix_ms":42}]}"#,
        ),
        (
            "/v1/presence/hold",
            200,
            r#"{"schema":"barge.presence-result/1","until_unix_ms":180000}"#,
        ),
        (
            "/v1/presence/release",
            200,
            r#"{"schema":"barge.presence-result/1","until_unix_ms":null}"#,
        ),
        (
            "/v1/power/cancel",
            200,
            r#"{"schema":"barge.power-cancel-result/1","cancelled":true}"#,
        ),
        (
            "/v1/power",
            202,
            r#"{"schema":"barge.power-result/1","action":"sleep","deadline_unix_ms":15042}"#,
        ),
        (
            "/v1/state",
            200,
            r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"pending":{"action":"sleep","deadline_unix_ms":15042},"machine_id":"mid-1","sealing_public_key":"1111111111111111111111111111111111111111111111111111111111111111","mac":"00:11:22:33:44:ff","broadcast":"127.0.0.1","load":{"user_active":true,"user_active_source":"idle_monitor","user_active_via":"presence_file","presence_source":"inhibitor"}}"#,
        ),
    ]);
    register_machine(&fixture, port);
    let status = fixture.json(&["machine", "status", "pc"]);
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(
        parse_document(&status)["data"]["machine_state"]["load"]["presence_source"],
        json!("inhibitor")
    );
    let human = fixture.run(&["machine", "status", "pc"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("user active (presence: inhibitor)"),
        "{}",
        stdout(&human)
    );
    parse_document(&fixture.json(&["machine", "discover", "--timeout", "0"]));
    parse_document(&fixture.json(&["machine", "list"]));
    let paired = fixture.json(&["machine", "pair", "pc", "--client-name", "MacBook"]);
    assert!(paired.status.success(), "{}", stderr(&paired));
    parse_document(&paired);
    let clients = fixture.json(&["machine", "clients", "pc"]);
    assert!(clients.status.success(), "{}", stderr(&clients));
    parse_document(&clients);
    let revoked = fixture.json(&["machine", "revoke", "pc", "cid-1"]);
    assert!(revoked.status.success(), "{}", stderr(&revoked));
    parse_document(&revoked);
    let paired_again = fixture.json(&["machine", "pair", "pc", "--client-name", "MacBook"]);
    assert!(paired_again.status.success(), "{}", stderr(&paired_again));
    let unpaired = fixture.json(&["machine", "unpair", "pc"]);
    assert!(unpaired.status.success(), "{}", stderr(&unpaired));
    parse_document(&unpaired);
    parse_document(&fixture.json(&["machine", "wake", "pc"]));
    parse_document(&fixture.json(&[
        "machine",
        "set",
        "pc",
        "--stop-command",
        r#"["/usr/bin/true"]"#,
    ]));
    parse_document(&fixture.json(&["machine", "stop", "pc"]));
    parse_document(&fixture.json(&["machine", "status", "pc"]));
    let active = |verb, duration| {
        parse_document(&fixture.json(&[
            "machine",
            "presence",
            verb,
            "pc",
            "--for",
            duration,
            "--reason",
            "streaming",
        ]))
    };
    assert_eq!(active("hold", "180"), active("active", "3m"));
    let released = parse_document(&fixture.json(&["machine", "presence", "release", "pc"]));
    let client_only =
        parse_document(&fixture.json(&["machine", "presence", "auto", "pc", "--client-only"]));
    assert_eq!(released, client_only);
    parse_document(&fixture.json(&["machine", "sleep", "pc"]));
    parse_document(&fixture.json(&["machine", "cancel", "pc"]));
    parse_document(&fixture.json(&["machine", "remove", "pc"]));
    let added = fixture.json(&[
        "machine",
        "add",
        "--name",
        "pc",
        "--hostname",
        "pc.local",
        "--mac",
        "00:11:22:33:44:ff",
    ]);
    assert!(added.status.success(), "{}", stderr(&added));
    parse_document(&added);

    // A reviewed move: the standalone plan is its own document, and apply
    // answers with the envelope that carries it and the doctor report.
    //
    // A documented known-link location in the fixture's own home points into the
    // moved folder and no binding records it, so the plan lists it and apply only
    // goes ahead with `--retarget-unrecorded`.
    let registry_link = home.join(".cargo/registry");
    std::fs::create_dir_all(registry_link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&destination, &registry_link).unwrap();
    let plan = fixture.run(&["move", "caches", "caches2", "--plan"]);
    assert!(plan.status.success(), "{}", stderr(&plan));
    let plan_document: Value = serde_json::from_slice(&plan.stdout).expect("a move plan");
    contract.check_shape("move-plan", &plan_document);
    assert!(
        !plan_document["bindings"].as_array().unwrap().is_empty(),
        "the applied link is carried in the plan: {plan_document}"
    );
    assert!(
        !plan_document["areas"].as_array().unwrap().is_empty(),
        "the area inside the moved folder is carried in the plan: {plan_document}"
    );
    assert!(
        !plan_document["unrecorded_links"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the unrecorded known link is listed: {plan_document}"
    );
    let plan_path = fixture.temp.child("move.json");
    std::fs::write(&plan_path, &plan.stdout).unwrap();
    let refused = fixture.run(&[
        "move",
        "--apply",
        "--plan",
        plan_path.to_str().unwrap(),
        "--confirm-stopped",
    ]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("--retarget-unrecorded"),
        "{}",
        stderr(&refused)
    );
    let applied = fixture.json(&[
        "move",
        "--apply",
        "--plan",
        plan_path.to_str().unwrap(),
        "--confirm-stopped",
        "--retarget-unrecorded",
    ]);
    assert!(applied.status.success(), "{}", stderr(&applied));
    parse_document(&applied);
    assert_eq!(
        std::fs::canonicalize(&registry_link).unwrap(),
        std::fs::canonicalize(fixture.mount.join("caches2/cargo/registry")).unwrap(),
        "the plan retargets the unrecorded known link"
    );

    // Class::Worktrees placement on the registered volume remains intact.
    let placed = fixture.json(&[
        "layout",
        "set",
        "worktrees",
        "--volume",
        "Builds",
        "--path",
        "worktrees",
    ]);
    assert!(placed.status.success(), "{}", stderr(&placed));
    parse_document(&placed);

    check_container_documents(&fixture);
    check_run_resolution_documents();
    check_platform_flag_carries_needs();
    run_platform_flag_resolves_a_display_target();
    check_run_targets_document();
    check_run_output_document();
    check_service_forward_document();

    // The other direction: a documented schema no command produced would let a
    // stale row pass unnoticed.
    let unseen = support::contract().unseen();
    assert!(unseen.is_empty(), "no command produced {unseen:?}");
}

fn check_ram_volume_documents() {
    let fixture = fixture();
    let absent_mount = fixture.state.join("absent-tmpfs");
    let absent_mount = absent_mount.to_str().unwrap();
    let ram = fixture.json(&[
        "volume",
        "add-ram",
        "--name",
        "RAM",
        "--size",
        "2GiB",
        "--mount",
        absent_mount,
    ]);
    assert!(ram.status.success(), "{}", stderr(&ram));
    let ram = parse_document(&ram);
    assert_eq!(ram["data"]["volume"]["ram"]["source"], "tmpfs");
    assert_eq!(ram["data"]["state"]["state"], "absent");
    for command in [&["volume", "list"][..], &["status"][..]] {
        let document = parse_document(&fixture.json(command));
        let volumes = document["data"]["volumes"].as_array().unwrap();
        let volume = volumes
            .iter()
            .find(|volume| volume["name"] == "RAM")
            .unwrap();
        assert_eq!(volume["ram"], ram["data"]["volume"]["ram"]);
    }

    let root = fixture.json(&[
        "scratch",
        "new",
        "--volume",
        "RAM",
        "--fallback",
        "Builds",
        "--project",
        "tests",
        "--label",
        "run",
    ]);
    assert!(root.status.success(), "{}", stderr(&root));
    let root = parse_document(&root);
    assert_eq!(root["data"]["volume_name"], "Builds");
    assert!(!PathBuf::from(absent_mount).exists());

    let managed = fixture.json(&["volume", "add-ram", "--name", "Managed", "--size", "2GiB"]);
    assert!(managed.status.success(), "{}", stderr(&managed));
    parse_document(&managed);
    let ejected = fixture.json(&["volume", "eject", "Managed"]);
    assert!(ejected.status.success(), "{}", stderr(&ejected));
    assert_eq!(parse_document(&ejected)["data"]["volume_name"], "Managed");
}

fn check_container_documents(fixture: &Fixture) {
    use std::sync::Arc;

    use barge::container::{
        ContainerClass, ContainerLeaseOutcome, ContainerLeaseRequest, ContainerOwner,
    };
    use barge::{Barge, FakeOs, ManualClock};

    std::fs::write(
        fixture.state.join("container-profiles.json"),
        r#"{"profiles":[{"name":"test","max":1}]}"#,
    )
    .unwrap();
    let barge = Barge::open_with(
        &fixture.state,
        Arc::new(FakeOs::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap();
    let outcome = barge
        .container_lease(&ContainerLeaseRequest {
            profile: "test".to_owned(),
            project: "recorded".to_owned(),
            owner: ContainerOwner::Checkout(fixture.home.clone()),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        })
        .unwrap();
    let ContainerLeaseOutcome::Leased(lease) = outcome else {
        panic!("expected a lease, got {outcome:?}");
    };
    let id = lease.id().to_owned();
    let active = parse_document(&fixture.json(&["container", "status"]));
    assert_eq!(active["data"]["leases"][0]["id"], id);
    assert!(active["data"]["leases"][0]["ended"].is_null());

    drop(lease);
    let ended = parse_document(&fixture.json(&["container", "status"]));
    assert_eq!(
        ended["data"]["leases"][0]["ended"]["reason"],
        "hold_released"
    );
    assert_eq!(ended["data"]["leases"][0]["ended"]["remove_volumes"], false);

    // A real success needs a running Colima profile, which this portable
    // fixture cannot create. Both spellings must refuse and retain the lease.
    for verb in ["release", "return"] {
        let output = fixture
            .barge(&["--json", "container", verb, &id])
            .env("PATH", &fixture.home)
            .env("COLIMA_HOME", &fixture.home)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert!(stdout(&output).is_empty());
        let error: Value = serde_json::from_str(&stderr(&output)).unwrap();
        assert_eq!(error["schema"], "barge.error/1");
        assert_eq!(error["error"]["kind"], "refused");
        assert_eq!(
            parse_document(&fixture.json(&["container", "status"]))["data"]["leases"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    // Simulate an already returned lease; both spellings are idempotent and
    // produce the same documented success envelope without a runtime.
    barge.container_return(&id).unwrap();
    let returned = parse_document(&fixture.json(&["container", "release", &id]));
    assert_eq!(returned["data"]["id"], id);
    assert_eq!(
        parse_document(&fixture.json(&["container", "release", &id])),
        returned
    );
    assert_eq!(
        parse_document(&fixture.json(&["container", "return", &id])),
        returned
    );
    let invalid = fixture.json(&["container", "release", "../bad"]);
    assert_eq!(invalid.status.code(), Some(2));
}

#[test]
fn every_error_document_goes_to_stderr_in_the_documented_shape() {
    let fixture = Fixture::new();
    let contract = Contract::load();

    let missing = fixture.json(&["volume", "status", "Missing"]);
    assert_eq!(missing.status.code(), Some(1), "{}", stderr(&missing));
    assert!(
        stdout(&missing).is_empty(),
        "an error document never goes to stdout: {}",
        stdout(&missing)
    );
    let document: Value = serde_json::from_slice(&missing.stderr).expect("a JSON error document");
    contract.check_error(&document);
    assert_eq!(document["error"]["kind"], "not_found");

    let usage = fixture.json(&["volume", "register"]);
    assert_eq!(usage.status.code(), Some(2), "{}", stderr(&usage));
    assert!(stdout(&usage).is_empty());
    let document: Value = serde_json::from_slice(&usage.stderr).expect("a JSON error document");
    contract.check_error(&document);
    assert_eq!(document["error"]["kind"], "usage");

    // Without `--json` the human summary is the error document's stand-in, and
    // it is still stderr only.
    let human = fixture.run(&["volume", "status", "Missing"]);
    assert_eq!(human.status.code(), Some(1));
    assert!(stdout(&human).is_empty());
    assert!(stderr(&human).starts_with("barge: "), "{}", stderr(&human));
}

#[test]
fn the_documented_shape_of_a_populated_prune_report_holds() {
    // The CLI's own prune fixture has nothing to evict, so the arrays would be
    // empty and their element shapes unchecked. Every entry type is the
    // library's, and the CLI prints the library's report unchanged, so the
    // documented element shapes are checked here against the real types.
    use barge::{
        EvictedRoot, KeepReason, KeptRoot, PruneReason, PruneReport, SkippedRoot, SweptRoot,
    };

    let report = PruneReport {
        volume: "Builds".to_string(),
        dry_run: true,
        free_before_bytes: 1,
        free_after_bytes: 2,
        freed_bytes: 3,
        reserve_bytes: 4,
        target_bytes: 5,
        floor_bytes: 6,
        evicted: vec![EvictedRoot {
            area: "oxide/pool".to_string(),
            id: "72ea0e6b".to_string(),
            label: "slot".to_string(),
            path: PathBuf::from("/tmp/slot-72ea0e6b"),
            bytes: 7,
            bytes_approximate: false,
            reason: PruneReason::SoftCap,
        }],
        kept: vec![KeptRoot {
            area: "oxide/pool".to_string(),
            id: "82ea0e6c".to_string(),
            label: "held".to_string(),
            bytes: 8,
            bytes_approximate: true,
            reason: KeepReason::Held,
            detail: Some("a consumer holds it".to_string()),
        }],
        swept: vec![SweptRoot {
            path: PathBuf::from("/tmp/.trash/x"),
            bytes: 9,
        }],
        trash_kept: vec![SkippedRoot {
            path: PathBuf::from("/tmp/.trash/y"),
            reason: "a nested mount".to_string(),
        }],
    };
    let document = serde_json::json!({ "schema": "barge.prune/1", "data": { "prune": report } });
    Contract::load().check(&document);
}

/// The OS this host is not, so a `<os>-any` container target never matches
/// the native host.
fn other_os() -> &'static str {
    if cfg!(target_os = "linux") {
        "macos"
    } else {
        "linux"
    }
}

fn platform_request(fixture: &Fixture, platform: Option<&str>) -> String {
    let mut request = json!({
        "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
        "command": ["not-run"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "local_allowed",
        "owner": {"checkout": fixture.home}
    });
    if let Some(platform) = platform {
        request["platform"] = json!(platform);
    }
    request.to_string()
}

fn declare_container_for(fixture: &Fixture, os: &str) {
    fs::write(
        fixture.state.join("run-targets.json"),
        json!({"local_container": [{"profile": "preview", "platforms": [format!("{os}-any")]}]})
            .to_string(),
    )
    .unwrap();
    fs::write(
        fixture.state.join("container-profiles.json"),
        r#"{"profiles":[{"name":"preview","max":0}]}"#,
    )
    .unwrap();
}

#[test]
fn run_resolve_platform_flag_replaces_the_request_platform() {
    let fixture = Fixture::new();
    let os = other_os();
    declare_container_for(&fixture, os);
    let flag = format!("{os}-any");
    let container = json!({"kind": "local_container", "profile": "preview"});

    let check_resolution = |output: &std::process::Output, expected: Value| {
        assert!(output.status.success(), "{}", stderr(output));
        let resolution = parse_document(output)["data"]["resolution"].clone();
        assert!(
            resolution["why"]
                .as_str()
                .is_some_and(|why| !why.is_empty()),
            "expected non-empty why in {resolution}"
        );
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&resolution[key], value, "field {key} in {resolution}");
        }
    };

    // The string form and the equals form both replace a differing platform.
    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--platform", flag.as_str()],
        &platform_request(&fixture, Some("local")),
    );
    check_resolution(&output, container.clone());

    let equals = format!("--platform={flag}");
    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", equals.as_str()],
        &platform_request(&fixture, None),
    );
    check_resolution(&output, container);

    // Without the flag the request's own platform decides: `any` is the host.
    let output = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json"],
        &platform_request(&fixture, Some("any")),
    );
    check_resolution(&output, json!({"kind": "local_native"}));

    // Human mode prints the `why` explanation.
    let human = run_with_stdin(
        &fixture,
        &["run", "resolve"],
        &platform_request(&fixture, Some("any")),
    );
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("host:"),
        "expected host why in human output: {}",
        stdout(&human)
    );
}

#[test]
fn run_platform_flag_rejects_bad_use_as_usage() {
    let fixture = Fixture::new();
    let cases: [(&[&str], &str); 5] = [
        (
            &["run", "resolve", "--json", "--platform"],
            "needs a platform",
        ),
        (
            &[
                "run",
                "resolve",
                "--json",
                "--platform",
                "any",
                "--platform",
                "local",
            ],
            "given once",
        ),
        (
            &["run", "resolve", "--json", "--platform", "linx-any"],
            "unknown os",
        ),
        (
            &["run", "status", "--platform", "any"],
            "--platform applies to",
        ),
        (
            &["run", "targets", "--platform", "linux-x86_64"],
            "--platform applies to",
        ),
    ];
    for (arguments, message) in cases {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
        assert!(
            stderr(&output).contains(message),
            "{arguments:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn run_cwd_flag_sets_overrides_and_rejects_bad_use_as_usage() {
    let fixture = Fixture::new();
    let (port, _) = stub_daemon_routes(vec![(
        "/v1/state",
        200,
        r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"mid-1","mode":"managed"}"#,
    )]);
    register_machine(&fixture, port);
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    fs::write(
        fixture.state.join("run-targets.json"),
        json!({"remote": [{"machine": "pc", "platform": platform, "max": 1}]}).to_string(),
    )
    .unwrap();

    // Without cwd (or when `--cwd .` overrides JSON cwd to None), the old stub
    // daemon without `"cwd"` capability is eligible.
    let with_cwd = json!({
        "platform": "any",
        "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
        "command": ["check"],
        "cwd": "crates/app",
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": {"checkout": fixture.home}
    });
    let skipped = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json"],
        &with_cwd.to_string(),
    );
    assert!(skipped.status.success(), "{}", stderr(&skipped));
    assert_eq!(
        parse_document(&skipped)["data"]["resolution"]["kind"],
        "denied"
    );

    let cleared = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--cwd", "."],
        &with_cwd.to_string(),
    );
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    assert_eq!(
        parse_document(&cleared)["data"]["resolution"]["kind"],
        "remote"
    );

    // `--cwd=crates/app` sets cwd when omitted from JSON, causing skip on the old daemon.
    let without_cwd = json!({
        "platform": "any",
        "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
        "command": ["check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": {"checkout": fixture.home}
    });
    let set_by_flag = run_with_stdin(
        &fixture,
        &["run", "resolve", "--json", "--cwd=crates/app"],
        &without_cwd.to_string(),
    );
    assert!(set_by_flag.status.success(), "{}", stderr(&set_by_flag));
    let res = &parse_document(&set_by_flag)["data"]["resolution"];
    assert_eq!(res["kind"], "denied");
    assert!(
        res["why"]
            .as_str()
            .unwrap()
            .contains("cwd needs a newer barged"),
        "{res}"
    );

    let cases: [(&[&str], &str); 5] = [
        (&["run", "resolve", "--json", "--cwd"], "needs a path"),
        (
            &["run", "resolve", "--json", "--cwd", "a", "--cwd", "b"],
            "given once",
        ),
        (
            &["run", "resolve", "--json", "--cwd", "../escape"],
            "must not contain '..'",
        ),
        (&["run", "remote", "--json", "--cwd", ".git"], ".git"),
        (
            &["run", "status", "--cwd", "crates/app"],
            "--cwd applies to",
        ),
    ];
    for (arguments, message) in cases {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
        assert!(
            stderr(&output).contains(message),
            "{arguments:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn run_resolve_validates_submodules_version_and_passes_checkout_through() {
    let fixture = Fixture::new();
    let owner = fixture.home.join("worktree");
    fs::create_dir_all(&owner).unwrap();
    fs::write(
        fixture.state.join("run-targets.json"),
        r#"{"remote":[{"machine":"build-pc","platform":"linux-x86_64","max":2}]}"#,
    )
    .unwrap();

    let v1_req = json!({
        "version": 1,
        "submodules": "checkout",
        "platform": "any",
        "source": {"repo": "https://github.com/org/repo.git", "base": "deadbeef", "tree": "cafebabe", "bundle": null, "patch": null},
        "command": ["cargo", "check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": {"checkout": owner}
    });
    let rejected = run_with_stdin(&fixture, &["run", "resolve", "--json"], &v1_req.to_string());
    assert_ne!(rejected.status.code(), Some(0));
    assert!(
        stderr(&rejected).contains("submodules require run version 2"),
        "{}",
        stderr(&rejected)
    );

    let v2_req = json!({
        "version": 2,
        "submodules": "checkout",
        "platform": "any",
        "source": {"repo": "https://github.com/org/repo.git", "base": "deadbeef", "tree": "cafebabe", "bundle": null, "patch": null},
        "command": ["cargo", "check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": {"checkout": owner}
    });
    let resolved = run_with_stdin(&fixture, &["run", "resolve", "--json"], &v2_req.to_string());
    assert!(resolved.status.success(), "{}", stderr(&resolved));
    let doc = parse_document(&resolved);
    assert_eq!(doc["data"]["resolution"]["kind"], "remote");
}

#[test]
fn status_overview_keeps_legacy_volumes_and_reports_missing_sources() {
    #[derive(serde::Deserialize)]
    struct LegacyStatus {
        volumes: Vec<Value>,
    }
    let fixture = Fixture::new();
    let output = fixture.json(&["status"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let document = parse_document(&output);
    Contract::load().check(&document);
    let legacy: LegacyStatus = serde_json::from_value(document["data"].clone()).unwrap();
    assert!(legacy.volumes.is_empty());
    assert_eq!(document["data"]["machines"]["entries"], json!([]));
    assert_eq!(document["data"]["work"]["run_leases"], json!([]));
    let human = stdout(&fixture.run(&["status"]));
    for heading in [
        "Storage",
        "Machines",
        "Work",
        "Network",
        "RAM: not configured",
        "Doctor: run barge doctor",
    ] {
        assert!(human.contains(heading), "{human}");
    }
    assert_eq!(
        parse_document(&fixture.json(&["status", "--storage"]))["data"]["volumes"],
        json!([])
    );

    fs::write(fixture.state.join("machines.json"), "broken").unwrap();
    fs::write(fixture.state.join("machine-leases.json"), "broken").unwrap();
    let document = parse_document(&fixture.json(&["status"]));
    Contract::load().check(&document);
    assert!(document["data"]["machines"]["error"].is_string());
    assert!(document["data"]["work"]["run_leases"].is_null());
    assert!(document["data"]["work"]["run_error"].is_string());
    assert_eq!(document["data"]["work"]["services_complete"], false);
}

#[test]
fn status_overview_observes_pending_machine_and_services() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon_routes(vec![(
        "/v1/state",
        200,
        r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"mid-1","pending":{"action":"sleep","deadline_unix_ms":2000000000000},"max_services":4,"services":[{"schema":"barge.service-status/1","id":"svc-1","phase":"running","lease_until_unix_ms":2000000000000,"ports":[],"active_tunnels":1}]}"#,
    )]);
    register_machine(&fixture, port);
    let document = parse_document(&fixture.json(&["status"]));
    Contract::load().check(&document);
    assert_eq!(
        document["data"]["machines"]["entries"][0]["state"],
        "pending"
    );
    assert_eq!(document["data"]["work"]["services"][0]["id"], "svc-1");
    assert_eq!(document["data"]["work"]["services_complete"], true);
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .all(|request| request.starts_with("GET ")));
}

#[test]
fn status_times_out_a_stalled_machine_without_waking_it() {
    use std::time::{Duration, Instant};
    let fixture = Fixture::new();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    register_machine(&fixture, listener.local_addr().unwrap().port());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let request = support::read_http_request(&mut stream).unwrap();
        thread::sleep(Duration::from_millis(1200));
        String::from_utf8(request).unwrap()
    });
    let start = Instant::now();
    let document = parse_document(&fixture.json(&["status"]));
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(
        document["data"]["machines"]["entries"][0]["state"],
        "unreachable"
    );
    assert_eq!(document["data"]["work"]["services_complete"], false);
    assert!(server.join().unwrap().starts_with("GET /v1/state?"));
}

#[test]
fn maintain_and_schedule_dry_run_follow_contract_and_surface_in_status() {
    let fixture = Fixture::new();

    // Before maintain runs, status reports "Housekeeping: not yet run".
    let before_human = stdout(&fixture.run(&["status"]));
    assert!(
        before_human.contains("Housekeeping: not yet run"),
        "{before_human}"
    );
    let before_json = parse_document(&fixture.json(&["status"]));
    assert!(before_json["data"]["housekeeping"]["last_run"].is_null());
    assert!(before_json["data"]["housekeeping"]["error"].is_null());

    // Register a volume, create an expired scratch root and an active one.
    assert!(fixture
        .run(&[
            "volume",
            "add",
            "--name",
            "Builds",
            "--mount",
            fixture.mount(),
        ])
        .status
        .success());
    let created = parse_document(&fixture.json(&[
        "scratch",
        "new",
        "--volume",
        "Builds",
        "--project",
        "effigy",
        "--label",
        "old",
        "--ttl",
        "0s",
    ]));
    let old_path = PathBuf::from(created["data"]["root"]["path"].as_str().unwrap());
    fs::write(old_path.join("artifact.bin"), vec![b'z'; 4096]).unwrap();

    // Dry-run previews reclamation without deleting or updating status.
    let dry = fixture.json(&["maintain", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    let dry_doc = parse_document(&dry);
    assert_eq!(dry_doc["data"]["maintain"]["dry_run"], true);
    assert_eq!(dry_doc["data"]["maintain"]["reclaimed_entries"], 1);
    assert!(old_path.exists());
    assert!(
        parse_document(&fixture.json(&["status"]))["data"]["housekeeping"]["last_run"].is_null()
    );

    // Live run deletes expired root and surfaces in `barge status`.
    let live = fixture.json(&["maintain", "--budget", "1m"]);
    assert!(live.status.success(), "{}", stderr(&live));
    let live_doc = parse_document(&live);
    assert_eq!(live_doc["data"]["maintain"]["dry_run"], false);
    assert_eq!(live_doc["data"]["maintain"]["complete"], true);
    assert_eq!(live_doc["data"]["maintain"]["reclaimed_entries"], 1);
    assert!(!old_path.exists());

    let after_human = stdout(&fixture.run(&["status"]));
    assert!(
        after_human.contains("Housekeeping: ") && after_human.contains("reclaimed"),
        "{after_human}"
    );
    let after_json = parse_document(&fixture.json(&["status"]));
    assert_eq!(
        after_json["data"]["housekeeping"]["last_run"]["reclaimed_entries"],
        1
    );

    // Scheduling dry-run shows the plist / systemd units and managed marker.
    let install_dry = fixture.json(&["maintain", "install", "--dry-run"]);
    assert!(install_dry.status.success(), "{}", stderr(&install_dry));
    let install_doc = parse_document(&install_dry);
    assert_eq!(install_doc["data"]["operation"], "install");
    assert_eq!(install_doc["data"]["dry_run"], true);
    let steps = install_doc["data"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(steps.contains("Managed by Barge maintain"), "{steps}");
    #[cfg(target_os = "macos")]
    assert!(steps.contains("<key>StartInterval</key>"), "{steps}");
    #[cfg(target_os = "linux")]
    assert!(steps.contains("OnUnitActiveSec=1h"), "{steps}");

    let uninstall_dry = fixture.json(&["maintain", "uninstall", "--dry-run"]);
    assert!(uninstall_dry.status.success(), "{}", stderr(&uninstall_dry));
    let uninstall_doc = parse_document(&uninstall_dry);
    assert_eq!(uninstall_doc["data"]["operation"], "uninstall");
    assert_eq!(uninstall_doc["data"]["dry_run"], true);

    // Usage checks and help.
    assert_eq!(
        fixture.run(&["maintain", "--budget", "0s"]).status.code(),
        Some(2)
    );
    assert_eq!(
        fixture.run(&["maintain", "--budget", "51m"]).status.code(),
        Some(2)
    );
    assert_eq!(fixture.run(&["maintain", "bogus"]).status.code(), Some(2));
    assert!(stdout(&fixture.run(&["maintain", "--help"])).contains("usage: barge maintain "));
    assert!(stdout(&fixture.run(&["maintain", "install", "--help"]))
        .contains("usage: barge maintain install "));
    assert!(stdout(&fixture.run(&["help", "storage"])).contains("maintain"));

    // Straggler reporting and exclusion conform to `barge.maintain/1` and `barge.status/1`.
    assert!(fixture
        .run(&["layout", "set", "scratch", "--volume", "Builds", "--path", "scratch",])
        .status
        .success());
    let loose_old = fixture.mount.join("scratch/effigy/loose-old");
    fs::create_dir_all(&loose_old).unwrap();
    let loose_file = loose_old.join("dump.bin");
    fs::write(&loose_file, vec![b'a'; 2048]).unwrap();
    let excluded_dir = fixture.mount.join("scratch/nucleus/r");
    fs::create_dir_all(&excluded_dir).unwrap();
    let excluded_file = excluded_dir.join("run.log");
    fs::write(&excluded_file, b"keep").unwrap();
    let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    for p in [&loose_file, &loose_old, &excluded_file, &excluded_dir] {
        fs::File::open(p)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old_time))
            .unwrap();
    }
    fs::write(
        fixture.state.join("maintain-config.json"),
        r#"{"budget_s":1800,"straggler_mode":"report","straggler_grace_s":60,"straggler_exclude":["nucleus/r"]}"#,
    )
    .unwrap();
    let straggler_run = fixture.json(&["maintain"]);
    assert!(straggler_run.status.success(), "{}", stderr(&straggler_run));
    let straggler_doc = parse_document(&straggler_run);
    assert_eq!(
        straggler_doc["data"]["maintain"]["straggler_mode"],
        "report"
    );
    assert_eq!(
        straggler_doc["data"]["maintain"]["stragglers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        straggler_doc["data"]["maintain"]["stragglers"][0]["inspection"],
        "full"
    );
    assert_eq!(
        straggler_doc["data"]["maintain"]["straggler_decisions"][0]["disposition"],
        "expired"
    );
    assert_eq!(
        straggler_doc["data"]["maintain"]["excluded"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let status_after = fixture.run(&["status"]);
    assert!(status_after.status.success(), "{}", stderr(&status_after));
    let status_human = stdout(&status_after);
    assert!(
        status_human.contains("Stragglers: 1 straggler"),
        "{status_human}"
    );
    assert!(
        status_human.contains("scheduled budget 30 min"),
        "{status_human}"
    );
    let status_doc = parse_document(&fixture.json(&["status"]));
    assert_eq!(
        status_doc["data"]["housekeeping"]["last_run"]["straggler_count"],
        1
    );
    assert_eq!(
        status_doc["data"]["housekeeping"]["scheduled_budget_s"],
        1800
    );

    fs::write(
        fixture.state.join("maintain-config.json"),
        r#"{"budget_s":3001}"#,
    )
    .unwrap();
    let invalid_budget = fixture.run(&["maintain"]);
    assert!(!invalid_budget.status.success());
    assert!(stderr(&invalid_budget).contains("budget_s"));
    assert!(stderr(&invalid_budget).contains("50 minutes"));
}

#[test]
fn maintain_reports_a_per_entry_failure_and_exits_nonzero() {
    let fixture = Fixture::new();
    assert!(fixture
        .run(&[
            "volume",
            "add",
            "--name",
            "Builds",
            "--mount",
            fixture.mount(),
        ])
        .status
        .success());
    assert!(fixture
        .run(&["layout", "set", "scratch", "--volume", "Builds", "--path", "scratch",])
        .status
        .success());
    let scratch = fixture.mount.join("scratch");
    let loose = scratch.join("old-straggler");
    fs::create_dir_all(&loose).unwrap();
    let file = loose.join("dump.bin");
    fs::write(&file, b"old").unwrap();
    let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    for path in [&file, &loose] {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old_time))
            .unwrap();
    }
    // A regular file where the straggler trash belongs makes this entry's
    // deletion fail without failing the whole pass.
    fs::write(scratch.join(".trash"), b"not-a-dir").unwrap();
    fs::write(
        fixture.state.join("maintain-config.json"),
        r#"{"straggler_mode":"delete","straggler_grace_s":1}"#,
    )
    .unwrap();

    let human = fixture.run(&["maintain", "--budget", "1m"]);
    assert_eq!(human.status.code(), Some(1), "{}", stderr(&human));
    let output = stdout(&human);
    assert!(output.contains("failed:"), "{output}");
    assert!(
        output.contains("straggler trash is not a directory"),
        "{output}"
    );
    assert!(!output.contains("paused at time limit"), "{output}");
    assert!(loose.is_dir());

    let json = fixture.json(&["maintain", "--budget", "1m"]);
    assert_eq!(json.status.code(), Some(1), "{}", stderr(&json));
    let document = parse_document(&json);
    assert_eq!(document["data"]["maintain"]["complete"], false);
    assert_eq!(document["data"]["maintain"]["dry_run"], false);
    assert!(
        document["data"]["maintain"]["entry_error"]
            .as_str()
            .unwrap()
            .contains("straggler trash is not a directory"),
        "{}",
        document["data"]["maintain"]
    );
}

#[test]
fn usage_and_status_show_cached_sizes_and_diagnose_an_unknown_cache() {
    let fixture = Fixture::new();
    let volume = fixture.run(&[
        "volume",
        "add",
        "--name",
        "Builds",
        "--mount",
        fixture.mount(),
    ]);
    assert!(volume.status.success(), "{}", stderr(&volume));
    let contract = Contract::load();
    let empty = parse_document(&fixture.json(&["usage", "--volume", "Builds"]));
    contract.check(&empty);
    assert!(empty["data"]["breakdown"][0]["measurement"].is_null());

    let cache_path = fixture.state.join("usage.json");
    let measured = fixture.mount.join("vms");
    fs::create_dir(&measured).unwrap();
    fs::write(measured.join("vm"), [1_u8; 8_192]).unwrap();
    let pass = fixture.run(&["maintain", "--dry-run"]);
    assert!(pass.status.success(), "{}", stderr(&pass));
    assert!(!cache_path.exists());
    let pass = fixture.run(&["maintain"]);
    assert!(pass.status.success(), "{}", stderr(&pass));
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    assert_eq!(cache["volumes"][0]["entries"][0]["path"], "vms");
    let old = &mut cache["volumes"][0]["entries"][0];
    assert_eq!(old["complete"], true);
    old["measured_at"] = json!(0);
    old["newest_mtime"] = json!(0);
    cache["volumes"][0]["entries"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "path": "partial-folder", "kind": "unmanaged", "bytes": 1, "files": 1,
            "newest_mtime": 0, "measured_at": 0, "complete": false
        }));
    let cached_bytes = serde_json::to_vec(&cache).unwrap();
    fs::write(&cache_path, &cached_bytes).unwrap();

    // Change the source without rerunning maintenance. Readers must still
    // return the recorded folder and size, even though that folder is gone.
    fs::rename(measured, fixture.mount.join("moved")).unwrap();
    let usage = parse_document(&fixture.json(&["usage", "--volume", "Builds"]));
    contract.check(&usage);
    let entries = &usage["data"]["breakdown"][0]["measurement"]["entries"];
    assert_eq!(
        entries[0]["bytes"],
        cache["volumes"][0]["entries"][0]["bytes"]
    );
    assert_eq!(entries[0]["path"], "vms");
    assert_eq!(entries[0]["stale"], true);
    assert_eq!(entries[0]["cleanup_candidate"], true);
    assert_eq!(entries[1]["cleanup_candidate"], false);
    let human = stdout(&fixture.run(&["usage"]));
    assert!(human.contains("cleanup candidates by size"));
    assert!(human.contains("1 B (partial) (stale)"));
    let status = parse_document(&fixture.json(&["status", "--storage"]));
    contract.check(&status);
    assert_eq!(
        status["data"]["usage"]["volumes"][0]["measurement"]["entries"],
        *entries
    );
    assert!(stdout(&fixture.run(&["status"])).contains("Builds usage: vms"));
    assert_eq!(fs::read(&cache_path).unwrap(), cached_bytes);

    cache["schema"] = json!("barge.usage/2");
    fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    let usage = fixture.json(&["usage"]);
    assert_eq!(usage.status.code(), Some(3));
    assert!(stderr(&usage).contains("barge.usage/2"));
    let status = parse_document(&fixture.json(&["status"]));
    assert!(status["data"]["usage"]["error"]
        .as_str()
        .unwrap()
        .contains("barge.usage/2"));
}
