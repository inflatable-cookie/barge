use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::transport::LocalTransport;

const SHORT: Duration = Duration::from_millis(400);

fn tcp(port: u16) -> HealthProbe {
    HealthProbe::new(
        ProbeKind::Tcp {
            host: "127.0.0.1".to_owned(),
            port,
        },
        SHORT,
    )
}

fn http(port: u16, path: &str, status: HttpStatus) -> HealthProbe {
    HealthProbe::new(
        ProbeKind::Http {
            host: "127.0.0.1".to_owned(),
            port,
            path: path.to_owned(),
            status,
            host_header: None,
        },
        SHORT,
    )
}

fn command(script: &str, timeout: Duration) -> HealthProbe {
    HealthProbe::new(
        ProbeKind::Exec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: Environment::default(),
        },
        timeout,
    )
}

/// A loopback port nothing listens on. Port 1 is privileged and sits below every
/// ephemeral range, so the kernel never uses it as a source port, which rules
/// out a connect looping back to this process.
pub(crate) const CLOSED_PORT: u16 = 1;

/// A loopback server that answers `responses.len()` connections. Each
/// response is written in parts with a short pause between them, so a
/// fragmented status line and a peer that closes after a prefix are both
/// exercised.
fn scripted_http_server(responses: Vec<Vec<&'static [u8]>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    thread::spawn(move || {
        for parts in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0u8; 256];
            let _ = stream.read(&mut request);
            for part in parts {
                if stream.write_all(part).is_err() {
                    break;
                }
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(30));
            }
        }
    });
    port
}

/// A loopback server that accepts and then says nothing until the returned
/// sender is dropped. Used to prove the probe's deadline ends a silent peer.
pub(crate) fn silent_server() -> (u16, mpsc::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let (release, hold) = mpsc::channel::<()>();
    thread::spawn(move || {
        let _accepted = listener.accept();
        let _ = hold.recv();
    });
    (port, release)
}

#[test]
fn an_http_health_check_keeps_the_status_it_read() {
    assert_eq!(http_status(b"HTTP/1.1 200 OK\r\n"), Some(200));
    assert_eq!(http_status(b"HTTP/1.0 302 Found\r\n"), Some(302));
    assert_eq!(http_status(b"HTTP/1.1 404 Not Found\n"), Some(404));
    assert_eq!(
        http_status(b"HTTP/1.1 500 Internal Server Error\r\n"),
        Some(500)
    );
    // An empty reason phrase is still a complete line (RFC 9112 requires the
    // space after the code and allows an empty reason).
    assert_eq!(http_status(b"HTTP/1.1 204 \r\n"), Some(204));
    // No complete status line: an incomplete or foreign answer stays in the
    // budgeted wait instead of becoming a refusal or a false readiness.
    assert_eq!(http_status(b"HTTP/1.1"), None);
    assert_eq!(http_status(b"HTTP/1.1 50"), None);
    assert_eq!(http_status(b"HTTP/1.1 abc nope\r\n"), None);
    assert_eq!(http_status(b"SSH-2.0-OpenSSH_9.0\r\n"), None);
    // A prefix without its terminator, or without the space and reason after
    // the code, is a partial response even when the three digits are there.
    assert_eq!(http_status(b"HTTP/1.1 500"), None);
    assert_eq!(http_status(b"HTTP/1.1 500 Internal Server Error"), None);
    assert_eq!(http_status(b"HTTP/1.1 200"), None);
    assert_eq!(http_status(b"HTTP/1.1 200\r\n"), None);
    // A line with a control byte in its reason is malformed.
    assert_eq!(http_status(b"HTTP/1.1 200 OK\x00\r\n"), None);
}

#[test]
fn a_tcp_probe_passes_on_a_listening_loopback_port_and_fails_on_a_closed_one() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let outcome = run_probe(&tcp(port), &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);

    let outcome = run_probe(&tcp(CLOSED_PORT), &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::Unreachable));
}

#[test]
fn an_http_probe_accepts_the_status_it_expects_and_names_any_other() {
    let transport = LocalTransport::new();
    let port = scripted_http_server(vec![vec![b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"]]);
    let outcome = run_probe(&http(port, "/healthz", HttpStatus::Success), &transport);
    assert_eq!(outcome.expect("valid probe"), ProbeOutcome::Ready);

    let port = scripted_http_server(vec![vec![b"HTTP/1.1 204 No Content\r\n\r\n"]]);
    let outcome = run_probe(&http(port, "/", HttpStatus::Exact(204)), &transport);
    assert_eq!(outcome.expect("valid probe"), ProbeOutcome::Ready);

    let port = scripted_http_server(vec![vec![b"HTTP/1.1 404 Not Found\r\n\r\n"]]);
    let outcome = run_probe(&http(port, "/", HttpStatus::Exact(404)), &transport);
    assert_eq!(outcome.expect("valid probe"), ProbeOutcome::Ready);

    let port = scripted_http_server(vec![vec![b"HTTP/1.1 404 Not Found\r\n\r\n"]]);
    let outcome = run_probe(&http(port, "/", HttpStatus::Success), &transport);
    assert_eq!(
        outcome.expect("valid probe"),
        ProbeOutcome::StatusMismatch(404)
    );

    let port = scripted_http_server(vec![vec![b"HTTP/1.1 500 Internal Server Error\r\n\r\n"]]);
    let outcome = run_probe(&http(port, "/", HttpStatus::Success), &transport);
    assert_eq!(
        outcome.expect("valid probe"),
        ProbeOutcome::StatusMismatch(500)
    );
}

#[test]
fn an_http_probe_fails_cleanly_on_a_malformed_or_closed_server() {
    let transport = LocalTransport::new();
    let port = scripted_http_server(vec![vec![b"SSH-2.0-OpenSSH_9.0\r\n"]]);
    let outcome = run_probe(&http(port, "/", HttpStatus::Success), &transport);
    assert_eq!(
        outcome.expect("valid probe"),
        ProbeOutcome::NotReady(ProbeFailure::NoStatusLine)
    );

    let outcome = run_probe(&http(CLOSED_PORT, "/", HttpStatus::Success), &transport);
    assert_eq!(
        outcome.expect("valid probe"),
        ProbeOutcome::NotReady(ProbeFailure::Unreachable)
    );
}

#[test]
fn a_silent_peer_is_ended_by_the_probe_timeout() {
    let (port, release) = silent_server();
    let probe = HealthProbe::new(
        ProbeKind::Http {
            host: "127.0.0.1".to_owned(),
            port,
            path: "/".to_owned(),
            status: HttpStatus::Success,
            host_header: None,
        },
        Duration::from_millis(200),
    );
    let started = Instant::now();
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the probe deadline ended the wait: {:?}",
        started.elapsed()
    );
    drop(release);
}

#[test]
fn a_status_line_split_across_reads_is_read_to_its_terminator() {
    let port = scripted_http_server(vec![vec![
        b"HTTP/1.1 500 Internal",
        b" Server Error\r\nContent-Length: 0\r\n\r\n",
    ]]);
    let outcome = run_probe(
        &http(port, "/health", HttpStatus::Success),
        &LocalTransport::new(),
    );
    assert_eq!(
        outcome.expect("valid probe"),
        ProbeOutcome::StatusMismatch(500)
    );
}

#[test]
fn a_truncated_ready_prefix_is_not_readiness() {
    // The peer answers `HTTP/1.1 200` and closes: incomplete, so it proves
    // nothing.
    let port = scripted_http_server(vec![vec![b"HTTP/1.1 200"]]);
    let outcome = run_probe(
        &http(port, "/", HttpStatus::Success),
        &LocalTransport::new(),
    );
    assert_eq!(
        outcome.expect("valid probe"),
        ProbeOutcome::NotReady(ProbeFailure::NoStatusLine)
    );
}

#[test]
fn a_command_probe_passes_on_exit_zero_and_names_its_exit_code() {
    let transport = LocalTransport::new();
    let outcome = run_probe(&command("exit 0", SHORT), &transport).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);

    let outcome = run_probe(&command("exit 3", SHORT), &transport).expect("valid probe");
    assert_eq!(
        outcome,
        ProbeOutcome::NotReady(ProbeFailure::CommandFailed {
            status: std::process::ExitStatus::from_raw(3 << 8)
        })
    );
}

#[test]
fn a_command_probe_deadline_kills_a_hung_command() {
    let started = Instant::now();
    let outcome = run_probe(
        &command("sleep 30", Duration::from_millis(200)),
        &LocalTransport::new(),
    )
    .expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the deadline ended the hung command: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_command_that_cannot_start_is_an_error_not_an_attempt_outcome() {
    let probe = HealthProbe::new(
        ProbeKind::Exec {
            argv: vec!["/nonexistent/barge-health-probe".into()],
            env: Environment::default(),
        },
        SHORT,
    );
    let error = run_probe(&probe, &LocalTransport::new()).expect_err("cannot start");
    assert!(matches!(error, HealthError::Command(_)), "{error:?}");
}

#[test]
fn diagnostics_never_show_command_output_or_environment_values() {
    let mut values = std::collections::BTreeMap::new();
    values.insert("PROBE_TOKEN".to_owned(), "s3cret-probe-value".to_owned());
    let probe = HealthProbe::new(
        ProbeKind::Exec {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                r#"printf '%s' "$PROBE_TOKEN"; exit 4"#.into(),
            ],
            env: Environment::from(values),
        },
        SHORT,
    );
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    let rendered = format!(
        "{outcome:?} {} {}",
        probe.describe(),
        probe_failure_text(&outcome)
    );
    assert!(!rendered.contains("s3cret"), "{rendered}");
    assert!(
        matches!(
            outcome,
            ProbeOutcome::NotReady(ProbeFailure::CommandFailed { status }) if status.code() == Some(4)
        ),
        "{outcome:?}"
    );
}

fn probe_failure_text(outcome: &ProbeOutcome) -> String {
    match outcome {
        ProbeOutcome::NotReady(failure) => failure.to_string(),
        _ => String::new(),
    }
}

#[test]
fn malformed_specs_are_refused_before_any_attempt() {
    let transport = LocalTransport::new();
    let cases = [
        HealthProbe::new(
            ProbeKind::Tcp {
                host: "127.0.0.1".to_owned(),
                port: 1,
            },
            Duration::ZERO,
        ),
        HealthProbe::new(
            ProbeKind::Tcp {
                host: String::new(),
                port: 1,
            },
            SHORT,
        ),
        HealthProbe::new(
            ProbeKind::Tcp {
                host: "bad host".to_owned(),
                port: 1,
            },
            SHORT,
        ),
        http(1, "healthz", HttpStatus::Success),
        http(1, "/ok\r\nX-Injected: 1", HttpStatus::Success),
        http(1, "/", HttpStatus::Exact(42)),
        HealthProbe::new(
            ProbeKind::Exec {
                argv: Vec::new(),
                env: Environment::default(),
            },
            SHORT,
        ),
    ];
    for probe in cases {
        let error = run_probe(&probe, &transport).expect_err("malformed spec");
        assert!(matches!(error, HealthError::InvalidSpec(_)), "{probe:?}");
    }
}

#[test]
fn only_ip_literals_and_localhost_are_accepted_as_hosts() {
    let tcp_to = |host: &str| {
        HealthProbe::new(
            ProbeKind::Tcp {
                host: host.to_owned(),
                port: 1,
            },
            SHORT,
        )
    };
    for host in ["127.0.0.1", "::1", "localhost", "LOCALHOST"] {
        assert!(validate(&tcp_to(host)).is_ok(), "{host} is accepted");
    }
    // A name is refused before any attempt, so Barge never resolves one.
    for host in ["example.test", "localhost.", "127.0.0.1.nip.io", "[::1]"] {
        let error = validate(&tcp_to(host)).expect_err("a name is refused");
        assert!(matches!(error, HealthError::InvalidSpec(_)), "{host}");
    }
    let http_to = HealthProbe::new(
        ProbeKind::Http {
            host: "example.test".to_owned(),
            port: 80,
            path: "/".to_owned(),
            status: HttpStatus::Success,
            host_header: None,
        },
        SHORT,
    );
    let error = run_probe(&http_to, &LocalTransport::new()).expect_err("a name is refused");
    assert!(matches!(error, HealthError::InvalidSpec(_)), "{error:?}");
}

#[test]
fn a_probe_describes_its_target_without_query_arguments_or_secrets() {
    assert_eq!(tcp(5432).describe(), "tcp://127.0.0.1:5432");
    assert_eq!(
        HealthProbe::new(
            ProbeKind::Http {
                host: "::1".to_owned(),
                port: 8080,
                path: "/health?token=abc".to_owned(),
                status: HttpStatus::Success,
                host_header: None,
            },
            SHORT,
        )
        .describe(),
        "http://[::1]:8080/<redacted>"
    );
    assert_eq!(
        command("echo secret; exit 0", SHORT).describe(),
        "command `/bin/sh`"
    );
}

#[test]
fn a_noisy_command_is_discarded_and_its_status_still_reported() {
    // Tens of megabytes of output must neither be captured nor delay the
    // status; the probe reports only how the command ended.
    let probe = command(
        "head -c 50000000 /dev/zero; exit 1",
        Duration::from_secs(20),
    );
    let started = Instant::now();
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(
        outcome,
        ProbeOutcome::NotReady(ProbeFailure::CommandFailed {
            status: std::process::ExitStatus::from_raw(1 << 8)
        })
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "output did not delay the status: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_noisy_hung_command_is_still_ended_at_its_deadline() {
    let probe = command(
        "head -c 50000000 /dev/zero; sleep 30",
        Duration::from_millis(300),
    );
    let started = Instant::now();
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the deadline ended the noisy hung command: {:?}",
        started.elapsed()
    );
}

#[test]
fn debug_output_of_every_public_wrapper_redacts_targets_and_values() {
    let token = "tok-SECRET-123";
    let http = HealthProbe::new(
        ProbeKind::Http {
            host: "127.0.0.1".to_owned(),
            port: 8080,
            path: format!("/health?token={token}"),
            status: HttpStatus::Success,
            host_header: None,
        },
        SHORT,
    );
    let config = ReadinessConfig {
        probe: http.clone(),
        budget: ReadinessBudget {
            total: SHORT,
            poll_interval: SHORT,
        },
    };
    let mut values = std::collections::BTreeMap::new();
    values.insert("PROBE_TOKEN".to_owned(), token.to_owned());
    let exec = HealthProbe::new(
        ProbeKind::Exec {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("echo {token}").into(),
            ],
            env: Environment::from(values),
        },
        SHORT,
    );
    let rendered = [
        format!("{http:?}"),
        format!("{:?}", http.kind),
        format!("{config:?}"),
        format!("{exec:?}"),
        format!("{:#?}", exec.kind),
        http.describe(),
        exec.describe(),
    ];
    for text in rendered {
        assert!(!text.contains(token), "{text}");
    }
}

#[test]
fn stuck_attempts_each_end_on_their_deadline_and_later_probes_still_pass() {
    // Each attempt connects to a peer that never answers. Every one must end on
    // its own deadline, and a localhost probe afterwards must still pass.
    let mut releases = Vec::new();
    for _ in 0..20 {
        let (port, release) = silent_server();
        releases.push(release);
        let started = Instant::now();
        let outcome = run_probe(
            &HealthProbe::new(
                ProbeKind::Http {
                    host: "127.0.0.1".to_owned(),
                    port,
                    path: "/".to_owned(),
                    status: HttpStatus::Success,
                    host_header: None,
                },
                Duration::from_millis(50),
            ),
            &LocalTransport::new(),
        )
        .expect("valid probe");
        assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::TimedOut));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "one stuck attempt ended on its deadline: {:?}",
            started.elapsed()
        );
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let outcome = run_probe(
        &HealthProbe::new(
            ProbeKind::Tcp {
                host: "localhost".to_owned(),
                port,
            },
            SHORT,
        ),
        &LocalTransport::new(),
    )
    .expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);
    drop(releases);
}

#[test]
fn a_secret_in_a_path_segment_never_reaches_diagnostics() {
    let token = "tok-PATH-SECRET-9";
    let probe = HealthProbe::new(
        ProbeKind::Http {
            host: "127.0.0.1".to_owned(),
            port: 8080,
            path: format!("/health/{token}"),
            status: HttpStatus::Success,
            host_header: None,
        },
        SHORT,
    );
    assert_eq!(probe.describe(), "http://127.0.0.1:8080/<redacted>");
    assert!(!probe.describe().contains(token));
    assert!(!format!("{probe:?}").contains(token));

    let labelled = probe.clone().labelled("the health endpoint");
    assert_eq!(labelled.describe(), "the health endpoint");
    assert!(!labelled.describe().contains(token));
    assert!(!format!("{labelled:?}").contains(token));

    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert!(!format!("{outcome:?}").contains(token));
}

/// A loopback server that records the request head of one connection, then
/// answers it with `response`.
fn recording_http_server(response: &'static [u8]) -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let (sent, received) = mpsc::channel();
    thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut head = Vec::new();
        let mut chunk = [0u8; 128];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") && head.len() < 1024 {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(count) => head.extend_from_slice(&chunk[..count]),
            }
        }
        let _ = sent.send(String::from_utf8_lossy(&head).into_owned());
        let _ = stream.write_all(response);
    });
    (port, received)
}

#[test]
fn an_http_probe_sends_its_host_header_override_to_an_ip_address() {
    let (port, received) = recording_http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let probe = http(port, "/healthz", HttpStatus::Success)
        .with_host_header("app.test:8080")
        .expect("valid host header");
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);
    // The server sends the head before its answer, so it is already recorded.
    let head = received
        .recv_timeout(Duration::from_secs(5))
        .expect("request head");
    assert!(head.contains("\r\nHost: app.test:8080\r\n"), "{head}");
    assert!(!head.contains("Host: 127.0.0.1"), "{head}");
}

#[test]
fn a_host_header_with_a_line_break_control_character_or_space_is_refused() {
    for value in [
        "",
        "app.test\r\nX-Injected: 1",
        "app.test\nX-Injected: 1",
        "app.test\0",
        "app.test\tx",
        "app test",
    ] {
        let error = http(CLOSED_PORT, "/", HttpStatus::Success)
            .with_host_header(value)
            .expect_err("a bad host header is refused");
        assert!(matches!(error, HealthError::InvalidSpec(_)), "{value:?}");

        // A spec built by hand with the same value fails at once as well.
        let mut probe = http(CLOSED_PORT, "/", HttpStatus::Success);
        if let ProbeKind::Http { host_header, .. } = &mut probe.kind {
            *host_header = Some(value.to_owned());
        }
        let error = run_probe(&probe, &LocalTransport::new()).expect_err("refused before attempt");
        assert!(matches!(error, HealthError::InvalidSpec(_)), "{value:?}");
    }
}

#[test]
fn a_host_header_is_only_taken_by_an_http_probe() {
    let error = tcp(CLOSED_PORT)
        .with_host_header("app.test")
        .expect_err("a TCP probe has no host header");
    assert!(matches!(error, HealthError::InvalidSpec(_)));
}

#[test]
fn a_fallback_address_is_tried_when_the_first_refuses() {
    // Nothing listens on the first address, so it refuses at once (or has no
    // loopback IPv6 here, which also fails fast). The listener is on 127.0.0.1
    // only, so the fallback is the address that answers. ::1 is not used:
    // macOS leaves it unanswered, so it times out rather than refusing.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let probe = HealthProbe::new(
        ProbeKind::Tcp {
            host: "::1".to_owned(),
            port,
        },
        SHORT,
    )
    .with_fallback_host("127.0.0.1");
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);
}

#[test]
fn a_probe_with_every_address_refused_reports_unreachable() {
    let probe = HealthProbe::new(
        ProbeKind::Tcp {
            host: "127.0.0.1".to_owned(),
            port: CLOSED_PORT,
        },
        SHORT,
    )
    .with_fallback_host("::1");
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::Unreachable));
}

#[test]
fn an_http_fallback_sends_the_host_header_of_the_address_it_reached() {
    let (port, received) = recording_http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let probe = HealthProbe::new(
        ProbeKind::Http {
            host: "::1".to_owned(),
            port,
            path: "/".to_owned(),
            status: HttpStatus::Success,
            host_header: None,
        },
        SHORT,
    )
    .with_fallback_host("127.0.0.1");
    let outcome = run_probe(&probe, &LocalTransport::new()).expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);
    let head = received
        .recv_timeout(Duration::from_secs(5))
        .expect("request head");
    assert!(head.contains("\r\nHost: 127.0.0.1\r\n"), "{head}");
}

#[test]
fn fallback_hosts_follow_the_same_rules_as_the_host() {
    let error = run_probe(
        &tcp(CLOSED_PORT).with_fallback_host("example.test"),
        &LocalTransport::new(),
    )
    .expect_err("a name is refused");
    assert!(matches!(error, HealthError::InvalidSpec(_)));

    let error = run_probe(
        &command("exit 0", SHORT).with_fallback_host("127.0.0.1"),
        &LocalTransport::new(),
    )
    .expect_err("a command takes no fallbacks");
    assert!(matches!(error, HealthError::InvalidSpec(_)));
}
