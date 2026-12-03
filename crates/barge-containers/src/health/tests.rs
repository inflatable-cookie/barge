use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError};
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
const CLOSED_PORT: u16 = 1;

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
        ProbeOutcome::NotReady(ProbeFailure::CommandFailed { code: Some(3) })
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
            ProbeOutcome::NotReady(ProbeFailure::CommandFailed { code: Some(4) })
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
fn a_probe_describes_its_target_without_query_arguments_or_secrets() {
    assert_eq!(tcp(5432).describe(), "tcp://127.0.0.1:5432");
    assert_eq!(
        HealthProbe::new(
            ProbeKind::Http {
                host: "::1".to_owned(),
                port: 8080,
                path: "/health?token=abc".to_owned(),
                status: HttpStatus::Success,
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

/// A resolver that outlives any probe deadline used here. The attempt must
/// return on time regardless; this thread is left to finish on its own.
pub(crate) fn stalled_resolve(_host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
    let until = Instant::now() + Duration::from_secs(5);
    while !RESOLVER_GATE.load(Ordering::SeqCst) && Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
    Ok(Vec::new())
}

/// Holds stalled lookups until a sandbox ends, or five seconds pass.
static RESOLVER_GATE: AtomicBool = AtomicBool::new(false);

/// Serialises the tests that use the shared resolver, so one test's stalled
/// lookups never occupy the pending cap during another.
static RESOLVER_TESTS: Mutex<()> = Mutex::new(());

/// Exclusive use of the shared resolver for one test. Dropping it releases any
/// stalled lookups and waits until none remain pending.
pub(crate) struct ResolverSandbox {
    _guard: MutexGuard<'static, ()>,
}

pub(crate) fn resolver_sandbox() -> ResolverSandbox {
    let guard = RESOLVER_TESTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    RESOLVER_GATE.store(false, Ordering::SeqCst);
    ResolverSandbox { _guard: guard }
}

impl Drop for ResolverSandbox {
    fn drop(&mut self) {
        RESOLVER_GATE.store(true, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(5);
        while pending_lookups() > 0 && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_stalled_resolver_cannot_hold_an_attempt_past_its_timeout() {
    let _sandbox = resolver_sandbox();
    let kinds = [
        ProbeKind::Tcp {
            host: "stalled.test".to_owned(),
            port: 80,
        },
        ProbeKind::Http {
            host: "stalled.test".to_owned(),
            port: 80,
            path: "/".to_owned(),
            status: HttpStatus::Success,
        },
    ];
    for kind in kinds {
        let started = Instant::now();
        let outcome = run_attempt(
            &kind,
            Duration::from_millis(200),
            &LocalTransport::new(),
            stalled_resolve,
        )
        .expect("valid probe");
        // The first attempt may time out on the resolver thread, or find it still
        // busy with a lookup from another test; either way it returns on time.
        assert!(
            matches!(
                outcome,
                ProbeOutcome::NotReady(ProbeFailure::TimedOut | ProbeFailure::ResolverBusy)
            ),
            "{outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{kind:?} returned on its deadline: {:?}",
            started.elapsed()
        );
    }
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
        ProbeOutcome::NotReady(ProbeFailure::CommandFailed { code: Some(1) })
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
fn repeated_stalled_attempts_each_return_on_their_own_deadline() {
    let _sandbox = resolver_sandbox();
    // Attempts for one stalled host share its lookup, so each waits only its
    // own 50ms timeout and none starts a second thread.
    let started = Instant::now();
    for _ in 0..25 {
        let attempt = Instant::now();
        let outcome = run_attempt(
            &ProbeKind::Tcp {
                host: "stalled-repeat.test".to_owned(),
                port: 80,
            },
            Duration::from_millis(50),
            &LocalTransport::new(),
            stalled_resolve,
        )
        .expect("valid probe");
        assert_eq!(outcome, ProbeOutcome::NotReady(ProbeFailure::TimedOut));
        assert!(
            attempt.elapsed() < Duration::from_millis(500),
            "one stalled attempt returned on its deadline: {:?}",
            attempt.elapsed()
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "all attempts returned promptly: {:?}",
        started.elapsed()
    );
}

/// A resolver that answers at once with loopback, for a host name a test can
/// reach.
fn healthy_resolve(_host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
}

#[test]
fn a_stalled_lookup_does_not_block_an_unrelated_healthy_host() {
    let _sandbox = resolver_sandbox();
    let stalled = thread::spawn(|| {
        run_attempt(
            &ProbeKind::Tcp {
                host: "stalled-unrelated.test".to_owned(),
                port: 80,
            },
            Duration::from_millis(100),
            &LocalTransport::new(),
            stalled_resolve,
        )
    });
    // Start the stalled lookup first, then prove a different healthy host still
    // resolves and connects while that lookup is outstanding.
    thread::sleep(Duration::from_millis(20));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let started = Instant::now();
    let outcome = run_attempt(
        &ProbeKind::Tcp {
            host: "healthy-unrelated.test".to_owned(),
            port,
        },
        Duration::from_secs(1),
        &LocalTransport::new(),
        healthy_resolve,
    )
    .expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "the healthy host did not wait on the stalled lookup: {:?}",
        started.elapsed()
    );
    let stalled_outcome = stalled.join().expect("stalled attempt thread");
    assert_eq!(
        stalled_outcome.expect("valid probe"),
        ProbeOutcome::NotReady(ProbeFailure::TimedOut)
    );
}

static SLOW_LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A resolver that takes a moment and counts its calls, for the shared-lookup
/// test.
fn slow_resolve(_host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    SLOW_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    thread::sleep(Duration::from_millis(500));
    Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
}

#[test]
fn concurrent_attempts_for_one_host_share_a_single_lookup() {
    let _sandbox = resolver_sandbox();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let workers: Vec<_> = (0..4)
        .map(|_| {
            thread::spawn(move || {
                run_attempt(
                    &ProbeKind::Tcp {
                        host: "shared-lookup.test".to_owned(),
                        port,
                    },
                    Duration::from_secs(3),
                    &LocalTransport::new(),
                    slow_resolve,
                )
            })
        })
        .collect();
    for worker in workers {
        let outcome = worker.join().expect("attempt thread").expect("valid probe");
        assert_eq!(outcome, ProbeOutcome::Ready);
    }
    assert_eq!(
        SLOW_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "four concurrent attempts made one lookup"
    );
}

#[test]
fn distinct_stalled_hosts_are_capped_so_resolver_threads_stay_bounded() {
    let _sandbox = resolver_sandbox();
    // Forty distinct stalled hosts exceed the pending cap, so some attempts
    // must return ResolverBusy at once instead of starting another thread.
    let started = Instant::now();
    let mut busy = 0;
    for index in 0..40 {
        let attempt = Instant::now();
        let outcome = run_attempt(
            &ProbeKind::Tcp {
                host: format!("cap-{index}.stalled.test"),
                port: 80,
            },
            Duration::from_millis(50),
            &LocalTransport::new(),
            stalled_resolve,
        )
        .expect("valid probe");
        match outcome {
            ProbeOutcome::NotReady(ProbeFailure::ResolverBusy) => busy += 1,
            ProbeOutcome::NotReady(ProbeFailure::TimedOut) => {}
            other => panic!("unexpected outcome {other:?}"),
        }
        assert!(
            attempt.elapsed() < Duration::from_millis(500),
            "one attempt returned on its deadline: {:?}",
            attempt.elapsed()
        );
    }
    assert!(busy >= 1, "the pending cap refused a new lookup");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "every attempt returned promptly: {:?}",
        started.elapsed()
    );
}

#[test]
fn an_ip_literal_never_waits_on_the_resolver() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    let started = Instant::now();
    let outcome = run_attempt(
        &ProbeKind::Tcp {
            host: "127.0.0.1".to_owned(),
            port,
        },
        SHORT,
        &LocalTransport::new(),
        stalled_resolve,
    )
    .expect("valid probe");
    assert_eq!(outcome, ProbeOutcome::Ready);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "an IP literal skipped the stalled resolver: {:?}",
        started.elapsed()
    );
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
