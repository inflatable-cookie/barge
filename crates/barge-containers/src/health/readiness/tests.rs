use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::health::sealed::Sealed;
use crate::health::tests::{silent_server, CLOSED_PORT};
use crate::health::{CommandProbeTransport, HttpStatus, ProbeKind};
use crate::transport::{LocalTransport, TransportSpec};
use crate::{Environment, Error};

/// Runs the first `failures` attempts as a failing command and every later one
/// as a passing command. Each attempt is one real local process.
#[derive(Debug)]
struct FlakyTransport {
    calls: Cell<u32>,
    failures: u32,
}

impl Sealed for FlakyTransport {}

impl CommandProbeTransport for FlakyTransport {
    fn command_status(&self, request: &TransportSpec) -> Result<ExitStatus, Error> {
        let call = self.calls.get();
        self.calls.set(call + 1);
        let script = if call < self.failures {
            "exit 1"
        } else {
            "exit 0"
        };
        let spec = TransportSpec::new(
            vec!["/bin/sh".into(), "-c".into(), script.into()],
            request.timeout,
            "flaky probe",
        );
        LocalTransport::new().command_status(&spec)
    }
}

fn flaky(failures: u32) -> FlakyTransport {
    FlakyTransport {
        calls: Cell::new(0),
        failures,
    }
}

fn command_config(script: &str, total: Duration, poll: Duration) -> ReadinessConfig {
    ReadinessConfig {
        probe: HealthProbe::new(
            ProbeKind::Exec {
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                env: Environment::default(),
            },
            Duration::from_millis(400),
        ),
        budget: ReadinessBudget {
            total,
            poll_interval: poll,
        },
    }
}

fn never_cancelled() -> bool {
    false
}

/// A loopback server that answers one connection with `status_line`.
fn answer_once(status_line: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0u8; 256];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(
                format!("{status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
        }
    });
    port
}

#[test]
fn a_wait_becomes_ready_after_repeated_failures() {
    let transport = flaky(2);
    let config = command_config("unused", Duration::from_secs(30), Duration::from_millis(1));
    let seen = RefCell::new(Vec::new());
    let outcome = wait_until_ready(&config, &transport, &never_cancelled, &mut |progress| {
        seen.borrow_mut()
            .push((progress.attempt, progress.last_failure.cloned()));
    })
    .expect("valid wait");

    assert_eq!(outcome, ReadinessOutcome::Ready { attempts: 3 });
    assert_eq!(
        seen.into_inner(),
        vec![
            (1, None),
            (
                2,
                Some(ProbeFailure::CommandFailed {
                    status: std::process::ExitStatus::from_raw(1 << 8)
                })
            ),
            (
                3,
                Some(ProbeFailure::CommandFailed {
                    status: std::process::ExitStatus::from_raw(1 << 8)
                })
            ),
        ]
    );
}

#[test]
fn a_wait_times_out_with_its_last_failure() {
    let started = Instant::now();
    let config = command_config("exit 7", Duration::from_secs(1), Duration::from_millis(5));
    let outcome = wait_until_ready(
        &config,
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {},
    )
    .expect("valid wait");

    let ReadinessOutcome::TimedOut {
        attempts,
        last_failure,
    } = outcome
    else {
        panic!("expected a timeout, got {outcome:?}");
    };
    assert!(attempts >= 2, "retried within the budget: {attempts}");
    assert_eq!(
        last_failure,
        Some(ProbeFailure::CommandFailed {
            status: std::process::ExitStatus::from_raw(7 << 8)
        })
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the budget bounded the wait: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_zero_budget_makes_no_attempt() {
    let config = command_config("exit 0", Duration::ZERO, Duration::from_millis(1));
    let mut calls = 0;
    let outcome = wait_until_ready(
        &config,
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {
            calls += 1;
        },
    )
    .expect("valid wait");
    assert_eq!(
        outcome,
        ReadinessOutcome::TimedOut {
            attempts: 0,
            last_failure: None,
        }
    );
    assert_eq!(calls, 0);
}

#[test]
fn cancellation_ends_the_wait_without_waiting_out_the_pause() {
    // The attempt fails, then the pause sees the cancellation: it must end the
    // wait rather than sleep the 30s poll interval.
    let transport = flaky(u32::MAX);
    let config = command_config("unused", Duration::from_secs(60), Duration::from_secs(30));
    let started = Instant::now();
    let outcome = wait_until_ready(
        &config,
        &transport,
        &|| transport.calls.get() >= 1,
        &mut |_| {},
    )
    .expect("valid wait");

    assert_eq!(outcome, ReadinessOutcome::Cancelled { attempts: 1 });
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the pause observed cancellation: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_wait_cancelled_before_it_starts_makes_no_attempt() {
    let config = command_config("exit 0", Duration::from_secs(5), Duration::from_millis(1));
    let mut calls = 0;
    let outcome = wait_until_ready(&config, &LocalTransport::new(), &|| true, &mut |_| {
        calls += 1;
    })
    .expect("valid wait");
    assert_eq!(outcome, ReadinessOutcome::Cancelled { attempts: 0 });
    assert_eq!(calls, 0);
}

#[test]
fn a_slow_progress_callback_cannot_start_an_attempt_past_the_budget() {
    // The attempt would pass, so any attempt started after the budget is a
    // visible regression rather than a silent timeout.
    let transport = flaky(0);
    let config = command_config(
        "exit 0",
        Duration::from_millis(50),
        Duration::from_millis(1),
    );
    let outcome = wait_until_ready(&config, &transport, &never_cancelled, &mut |_| {
        thread::sleep(Duration::from_millis(100));
    })
    .expect("valid wait");
    assert_eq!(
        outcome,
        ReadinessOutcome::TimedOut {
            attempts: 0,
            last_failure: None,
        }
    );
    assert_eq!(transport.calls.get(), 0, "no attempt was started");
}

#[test]
fn cancellation_set_during_progress_wins_over_a_passing_attempt() {
    let transport = flaky(0);
    let cancelled = Cell::new(false);
    let config = command_config("exit 0", Duration::from_secs(5), Duration::from_millis(1));
    let outcome = wait_until_ready(&config, &transport, &|| cancelled.get(), &mut |_| {
        cancelled.set(true)
    })
    .expect("valid wait");
    assert_eq!(outcome, ReadinessOutcome::Cancelled { attempts: 0 });
    assert_eq!(transport.calls.get(), 0, "no attempt was started");
}

#[test]
fn a_host_name_fails_the_wait_before_any_attempt() {
    // Barge does not resolve names, so a wait for a host name is refused up
    // front rather than spending its budget on attempts that cannot start.
    let config = ReadinessConfig {
        probe: HealthProbe::new(
            ProbeKind::Tcp {
                host: "stalled.test".to_owned(),
                port: 80,
            },
            Duration::from_millis(200),
        ),
        budget: ReadinessBudget {
            total: Duration::from_secs(5),
            poll_interval: Duration::from_millis(5),
        },
    };
    let mut calls = 0;
    let started = Instant::now();
    let error = wait_until_ready(
        &config,
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {
            calls += 1;
        },
    )
    .expect_err("a host name is refused");
    assert!(matches!(error, HealthError::InvalidSpec(_)), "{error:?}");
    assert_eq!(calls, 0, "no attempt was started");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the refusal was immediate: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_definite_http_status_ends_the_wait_at_once() {
    let port = answer_once("HTTP/1.1 500 Internal Server Error");
    let config = ReadinessConfig {
        probe: HealthProbe::new(
            ProbeKind::Http {
                host: "127.0.0.1".to_owned(),
                port,
                path: "/health".to_owned(),
                status: HttpStatus::Success,
                host_header: None,
            },
            Duration::from_millis(400),
        ),
        budget: ReadinessBudget {
            total: Duration::from_secs(300),
            poll_interval: Duration::from_millis(250),
        },
    };
    let started = Instant::now();
    let outcome = wait_until_ready(
        &config,
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {},
    )
    .expect("valid wait");
    assert_eq!(
        outcome,
        ReadinessOutcome::StatusMismatch {
            status: 500,
            attempts: 1,
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a definite status is terminal: {:?}",
        started.elapsed()
    );
}

#[test]
fn each_attempt_is_cut_to_the_time_left_in_the_budget() {
    let (port, release) = silent_server();
    let config = ReadinessConfig {
        probe: HealthProbe::new(
            ProbeKind::Http {
                host: "127.0.0.1".to_owned(),
                port,
                path: "/".to_owned(),
                status: HttpStatus::Success,
                host_header: None,
            },
            Duration::from_secs(10),
        ),
        budget: ReadinessBudget {
            total: Duration::from_millis(200),
            poll_interval: Duration::from_millis(5),
        },
    };
    let started = Instant::now();
    let outcome = wait_until_ready(
        &config,
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {},
    )
    .expect("valid wait");
    // The attempt ran out of the budget, not its own timeout, so it does not
    // stand as the last failure.
    assert_eq!(
        outcome,
        ReadinessOutcome::TimedOut {
            attempts: 1,
            last_failure: None,
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the 10s probe timeout was cut to the 200ms budget: {:?}",
        started.elapsed()
    );
    drop(release);
}

#[test]
fn an_invalid_spec_fails_before_any_attempt() {
    let mut config = command_config("exit 0", Duration::from_secs(5), Duration::from_millis(1));
    config.probe.timeout = Duration::ZERO;
    let mut calls = 0;
    let error = wait_until_ready(
        &config,
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {
            calls += 1;
        },
    )
    .expect_err("zero probe timeout");
    assert!(matches!(error, HealthError::InvalidSpec(_)));
    assert_eq!(calls, 0);
}

fn tcp_to(port: u16) -> HealthProbe {
    HealthProbe::new(
        ProbeKind::Tcp {
            host: "127.0.0.1".to_owned(),
            port,
        },
        Duration::from_millis(400),
    )
}

fn live_tcp_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("local addr").port();
    (listener, port)
}

fn budget() -> ReadinessBudget {
    ReadinessBudget {
        total: Duration::from_secs(5),
        poll_interval: Duration::from_millis(5),
    }
}

#[test]
fn a_per_attempt_resolver_is_asked_again_on_every_attempt() {
    // The first attempt resolves to a port nothing listens on; the second
    // resolves to a live one, so only a fresh resolution can pass.
    let (_listener, live) = live_tcp_port();
    let calls = Cell::new(0_u32);
    let mut resolve = || {
        let call = calls.get();
        calls.set(call + 1);
        Ok(tcp_to(if call == 0 { CLOSED_PORT } else { live }))
    };
    let outcome = wait_until_ready_with(
        budget(),
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {},
        &mut resolve,
    )
    .expect("valid wait");

    assert_eq!(outcome, ReadinessOutcome::Ready { attempts: 2 });
    assert_eq!(calls.get(), 2);
}

#[test]
fn a_resolver_failure_is_a_failed_attempt_that_is_retried_and_reported() {
    let (_listener, live) = live_tcp_port();
    let calls = Cell::new(0_u32);
    let seen = RefCell::new(Vec::new());
    let mut resolve = || {
        let call = calls.get();
        calls.set(call + 1);
        if call == 0 {
            Err(ProbeFailure::Unresolved)
        } else {
            Ok(tcp_to(live))
        }
    };
    let outcome = wait_until_ready_with(
        budget(),
        &LocalTransport::new(),
        &never_cancelled,
        &mut |progress| {
            seen.borrow_mut()
                .push((progress.attempt, progress.last_failure.cloned()));
        },
        &mut resolve,
    )
    .expect("valid wait");

    assert_eq!(outcome, ReadinessOutcome::Ready { attempts: 2 });
    assert_eq!(
        seen.into_inner(),
        vec![(1, None), (2, Some(ProbeFailure::Unresolved))]
    );
}

#[test]
fn a_resolved_host_name_ends_the_wait_as_an_invalid_spec() {
    // Barge never resolves a name, so a resolver that hands back one fails the
    // wait at once, the same as a static spec would.
    let calls = Cell::new(0_u32);
    let mut resolve = || {
        calls.set(calls.get() + 1);
        Ok(HealthProbe::new(
            ProbeKind::Tcp {
                host: "stalled.test".to_owned(),
                port: 80,
            },
            Duration::from_millis(200),
        ))
    };
    let error = wait_until_ready_with(
        budget(),
        &LocalTransport::new(),
        &never_cancelled,
        &mut |_| {},
        &mut resolve,
    )
    .expect_err("a host name is refused");

    assert!(matches!(error, HealthError::InvalidSpec(_)));
    assert_eq!(calls.get(), 1);
}
