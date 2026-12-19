use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use barge::run::{
    Fallback, OutputRecord, OutputSpec, OutputStatus, PlatformConstraint, Resolution, RunSource,
    RunSourceMode,
};

use super::output::fetch_verified_output;
use super::source::{Payload, Upload};
use super::wake::WakeClock;
use super::*;
use crate::daemon::RunFile;

const REPO: &str = "fixture";
const BASE: &str = "0123456789abcdef0123456789abcdef01234567";

fn fixture() -> (tempfile::TempDir, MachineLease, RunRequest) {
    let tmp = tempfile::tempdir().unwrap();
    let account = tmp.path().join("account");
    let barge = barge::Barge::open_with(
        account.clone(),
        barge::os::platform(),
        Arc::new(barge::SystemClock::new()),
    )
    .unwrap();
    std::fs::write(
        account.join("run-targets.json"),
        r#"{"remote":[{"machine":"pc","platform":"linux-x86_64","max":1}]}"#,
    )
    .unwrap();
    let bundle = tmp.path().join("unused.bundle");
    std::fs::write(&bundle, b"fixture bundle").unwrap();
    let request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        version: Default::default(),
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: REPO.to_owned(),
            base: BASE.to_owned(),
            tree: BASE.to_owned(),
            bundle: Some(bundle),
            archive: None,
            patch: None,
        },
        command: vec!["test".to_owned()],
        cwd: None,
        env: Default::default(),
        env_place_defaults: Default::default(),
        budget: Duration::from_secs(10),
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner: RunOwner::Checkout(tmp.path().to_owned()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        submodules: None,
    };
    let Resolution::Remote { lease, .. } = barge.run_resolve(&request, None, &mut |_| {}).unwrap()
    else {
        panic!("fixture must resolve to a machine");
    };
    (tmp, lease, request)
}

#[derive(Debug)]
struct ManualWakeClock(Mutex<Instant>);

impl Default for ManualWakeClock {
    fn default() -> Self {
        Self(Mutex::new(Instant::now()))
    }
}

impl WakeClock for ManualWakeClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }

    fn sleep(&self, delay: Duration) {
        *self.0.lock().unwrap() += delay;
    }
}

#[derive(Default)]
struct Fake {
    clock: ManualWakeClock,
    reject_have: bool,
    missing_base: bool,
    have_connection_failures: usize,
    have_response_failures: usize,
    have_delay: Duration,
    probe_delay: Duration,
    upload_connection_failures: usize,
    archive_upload_calls: std::sync::atomic::AtomicUsize,
    reject_start: bool,
    lose_start: bool,
    lose_stream: bool,
    lose_result: bool,
    require_cancel_before_result: bool,
    toolchain_failure: bool,
    started: Mutex<Option<RunStartRequest>>,
    have_calls: std::sync::atomic::AtomicUsize,
    upload_calls: std::sync::atomic::AtomicUsize,
    upload_request_ids: Mutex<Vec<String>>,
    probe_calls: std::sync::atomic::AtomicUsize,
    probe_responses: Mutex<VecDeque<Result<PowerState>>>,
    cancel_after_probe: Option<Arc<AtomicBool>>,
    cancelled: AtomicBool,
    cancel_calls: std::sync::atomic::AtomicUsize,
    silent: Option<(mpsc::SyncSender<()>, Mutex<mpsc::Receiver<()>>)>,
    stream_started: Option<mpsc::SyncSender<()>>,
}

impl Fake {
    fn final_result(&self, outcome: RunOutcome) -> RunFinishResponse {
        let start = self.started.lock().unwrap();
        let start = start.as_ref().unwrap();
        RunFinishResponse::new(
            &start.request_id,
            RunResult {
                machine: "pc".to_owned(),
                platform: barge::run::Platform {
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                },
                repo: start.repo.clone(),
                base: start.base.clone(),
                tree: start.expected_tree.clone(),
                patch_digest: None,
                toolchain: None,
                command: start.command.clone(),
                cwd: start.cwd.clone(),
                started_ms: 1,
                finished_ms: 2,
                waking_ms: None,
                failed_stage: None,
                outcome,
                log: LogRef {
                    digest: digest(b"stdout\xff"),
                    location: format!("{LOG_PATH}{}", start.request_id),
                },
                area: None,
                outputs: Vec::new(),
                source_mode: None,
                image: None,
                mode: None,
                labels: Vec::new(),
            },
        )
    }
}

impl Transport for Fake {
    fn probe(&self) -> Result<PowerState> {
        self.probe_calls.fetch_add(1, Ordering::Relaxed);
        if !self.probe_delay.is_zero() {
            self.clock.sleep(self.probe_delay);
        }
        let response = self
            .probe_responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(PowerState::Awake));
        if let Some(cancelled) = &self.cancel_after_probe {
            cancelled.store(true, Ordering::Relaxed);
        }
        response
    }

    fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse> {
        if !self.have_delay.is_zero() {
            self.clock.sleep(self.have_delay);
        }
        let attempt = self.have_calls.fetch_add(1, Ordering::Relaxed);
        if attempt < self.have_connection_failures {
            return Err(Error::unsent("network still resuming"));
        }
        if attempt < self.have_connection_failures + self.have_response_failures {
            return Err(Error::after_response(
                ErrorKind::Unreachable,
                "have response was interrupted",
            ));
        }
        if self.reject_have {
            return Err(Error::refused("mirror unavailable"));
        }
        Ok(RunHaveResponse::new(
            &request.repo,
            if self.missing_base {
                Vec::new()
            } else {
                vec![BASE.to_owned()]
            },
        ))
    }

    fn upload(&self, request: &RunUploadRequest) -> Result<RunUploadResponse> {
        let attempt = self.upload_calls.fetch_add(1, Ordering::Relaxed);
        self.upload_request_ids
            .lock()
            .unwrap()
            .push(request.request_id.clone());
        let archive_digest = request
            .archive_base64
            .as_deref()
            .and_then(base64::decode)
            .map(|bytes| digest(&bytes));
        if archive_digest.is_some() {
            self.archive_upload_calls.fetch_add(1, Ordering::Relaxed);
        }
        if attempt < self.upload_connection_failures {
            return Err(Error::unsent("network still resuming during upload"));
        }
        Ok(RunUploadResponse::new(
            &request.request_id,
            &request.repo,
            request.bundle_base64.is_some(),
            None,
        )
        .with_archive_digest(archive_digest))
    }

    fn start(&self, request: &RunStartRequest) -> Result<bool> {
        if self.reject_start {
            return Err(Error::refused("slot busy"));
        }
        assert!(self
            .started
            .lock()
            .unwrap()
            .replace(request.clone())
            .is_none());
        if self.lose_start {
            return Err(Error::new(ErrorKind::Unreachable, "start response lost"));
        }
        Ok(true)
    }

    fn stream(
        &self,
        _: &str,
        _: Duration,
        _: Option<Duration>,
        events: &mut dyn FnMut(RunStreamEvent) -> Result<bool>,
    ) -> Result<()> {
        if self.lose_stream {
            return Err(Error::new(ErrorKind::Unreachable, "stream lost"));
        }
        let outcome = if let Some((_, wait)) = &self.silent {
            if let Some(started) = &self.stream_started {
                started.send(()).unwrap();
            }
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            RunOutcome::Cancelled
        } else if self.toolchain_failure {
            events(RunStreamEvent::new(
                1,
                1,
                RunStreamEventKind::Stage {
                    stage: RunStage::Toolchain,
                },
            ))?;
            RunOutcome::Infrastructure {
                stage: RunStage::Toolchain,
                reason: "rustup unavailable".to_owned(),
            }
        } else {
            for (seq, stage) in [
                (1, RunStage::Syncing),
                (2, RunStage::Toolchain),
                (3, RunStage::Running),
            ] {
                events(RunStreamEvent::new(
                    seq,
                    1,
                    RunStreamEventKind::Stage { stage },
                ))?;
            }
            events(RunStreamEvent::new(
                4,
                1,
                RunStreamEventKind::Output {
                    stream: RunOutputStream::Stdout,
                    data_base64: base64::encode(b"stdout\xff"),
                },
            ))?;
            RunOutcome::Exited { code: 42 }
        };
        events(RunStreamEvent::new(
            5,
            2,
            RunStreamEventKind::Finished {
                result: Box::new(self.final_result(outcome).result),
            },
        ))?;
        Ok(())
    }

    fn result(&self, _: &str) -> Result<RunFinishResponse> {
        if self.require_cancel_before_result {
            assert_eq!(self.cancel_calls.load(Ordering::Relaxed), 1);
        }
        if self.lose_result {
            return Err(Error::new(ErrorKind::Unreachable, "result lost"));
        }
        Ok(self.final_result(RunOutcome::Exited { code: 42 }))
    }

    fn cancel(&self, _: &str) {
        self.cancel_calls.fetch_add(1, Ordering::Relaxed);
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some((sent, _)) = &self.silent {
            sent.try_send(()).unwrap();
        }
    }
}

fn execute_fake(
    fake: &Fake,
    events: &mut dyn FnMut(RunEvent),
    cancel: Option<&AtomicBool>,
) -> Result<RunResult> {
    execute_fake_with_wake(fake, events, cancel, None)
}

fn execute_fake_with_wake(
    fake: &Fake,
    events: &mut dyn FnMut(RunEvent),
    cancel: Option<&AtomicBool>,
    wake_timeout: Option<Duration>,
) -> Result<RunResult> {
    let (_tmp, lease, request) = fixture();
    let wake_window = wake_timeout.map(|timeout| WakeWindow::with_clock(timeout, &fake.clock));
    execute(
        fake,
        &lease,
        &request,
        initial_result(&lease, &request, None),
        wake_window,
        events,
        cancel,
    )
}

#[test]
fn an_unregistered_machine_fails_at_connecting() {
    let (_tmp, lease, request) = fixture();
    let missing = run_remote(&lease, &request, &mut |event| {
        panic!("an unregistered machine emitted {event:?}");
    })
    .unwrap();
    assert!(matches!(
        missing.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Connecting,
            ref reason,
        } if reason.contains("not registered")
    ));
    assert_eq!(missing.platform, *lease.platform());
    assert_eq!(missing.waking_ms, None);
}

#[test]
fn a_daemon_refusal_stays_at_connecting() {
    let mut waking_ms = None;
    let outcome = connect(
        "pc",
        || Err::<(PowerState, ()), _>(Error::refused("client is not authorized")),
        || panic!("a daemon refusal triggered wake"),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |event| panic!("a daemon refusal emitted {event:?}"),
        None,
    )
    .unwrap_err();
    assert_eq!(waking_ms, None);
    assert_eq!(
        outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Connecting,
            reason: "client is not authorized".to_owned(),
        }
    );
}

#[test]
fn a_woken_machine_is_probed_again_and_reports_wake_time() {
    for first_probe in [Err(Error::unsent("offline")), Ok((PowerState::Asleep, ()))] {
        let sent = Cell::new(false);
        let mut first_probe = Some(first_probe);
        let mut events = Vec::new();
        let mut waking_ms = None;
        connect(
            "pc",
            || {
                first_probe.take().unwrap_or_else(|| {
                    assert!(sent.get(), "probe retried before wake");
                    Ok((PowerState::Awake, ()))
                })
            },
            || {
                assert!(!sent.replace(true), "wake was sent more than once");
                Ok(())
            },
            WAKE_TIMEOUT,
            &mut waking_ms,
            &mut |event| events.push(event),
            None,
        )
        .unwrap();
        assert!(sent.get());
        assert!(waking_ms.is_some());
        assert_eq!(events, [RunEvent::Stage(RunStage::Waking)]);
    }
}

#[test]
fn connect_accepts_an_awake_probe_at_the_wake_deadline() {
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let connection = connect(
        "pc",
        || {
            if probes.replace(probes.get() + 1) == 0 {
                Ok((PowerState::Asleep, ()))
            } else {
                Ok((PowerState::Awake, ()))
            }
        },
        || Ok(()),
        Duration::ZERO,
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap();

    assert_eq!(probes.get(), 2);
    assert!(connection.wake_window.is_some());
    assert!(waking_ms.is_some());
}

#[test]
fn connect_accepts_a_later_awake_probe_that_returns_after_the_wake_deadline() {
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let connection = connect(
        "pc",
        || match probes.replace(probes.get() + 1) {
            0 | 1 => Ok((PowerState::Asleep, ())),
            2 => {
                std::thread::sleep(Duration::from_millis(500));
                Ok((PowerState::Awake, ()))
            }
            _ => panic!("unexpected extra probe"),
        },
        || Ok(()),
        Duration::from_millis(1_400),
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap();

    assert_eq!(probes.get(), 3);
    assert!(connection.wake_window.is_some());
    assert!(waking_ms.is_some());
}

#[test]
fn configured_wake_command_runs_in_the_run_waking_stage_without_wol() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("ran");
    let script = temp.path().join("wake");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let machine = Machine::discovered("vm-id", "vm", "localhost", 9777)
        .unwrap()
        .with_wake_command(Some(vec![script.display().to_string()]))
        .unwrap();
    let probes = Cell::new(0);
    let mut waking_ms = None;
    connect(
        "vm",
        || {
            if probes.replace(probes.get() + 1) == 0 {
                Err(Error::unsent("offline"))
            } else {
                Ok((PowerState::Awake, ()))
            }
        },
        || wake_configured(&machine, &NoPackets).map(|_| ()),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap();

    assert!(
        marker.exists(),
        "run waking stage did not execute the command"
    );
    assert!(waking_ms.is_some());
}

#[test]
fn a_failed_wake_command_is_a_note_when_the_machine_answers_awake() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("wake");
    std::fs::write(&script, "#!/bin/sh\nexit 2\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let machine = Machine::new_without_mac("vm", "localhost")
        .unwrap()
        .with_wake_command(Some(vec![script.display().to_string()]))
        .unwrap();
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let mut events = Vec::new();

    let connection = connect(
        "vm",
        || match probes.replace(probes.get() + 1) {
            0 => Err::<(PowerState, &str), _>(Error::unsent("offline")),
            1 => Ok((PowerState::Awake, "ready")),
            _ => panic!("unexpected extra wake probe"),
        },
        || wake_configured(&machine, &NoPackets).map(|_| ()),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |event| events.push(event),
        None,
    )
    .unwrap();

    assert_eq!(connection.client, "ready");
    assert_eq!(probes.get(), 2);
    assert!(events.iter().any(|event| matches!(
        event,
        RunEvent::Note(message)
            if message.contains("exit status: 2") && message.contains("answered awake")
    )));
}

#[test]
fn a_failed_wake_command_keeps_its_error_when_the_machine_stays_unreachable() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("wake");
    std::fs::write(&script, "#!/bin/sh\nexit 2\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let machine = Machine::new_without_mac("vm", "localhost")
        .unwrap()
        .with_wake_command(Some(vec![script.display().to_string()]))
        .unwrap();
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let mut events = Vec::new();

    let outcome = connect(
        "vm",
        || {
            probes.set(probes.get() + 1);
            Err::<(PowerState, ()), _>(Error::unsent("offline"))
        },
        || wake_configured(&machine, &NoPackets).map(|_| ()),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |event| events.push(event),
        None,
    )
    .unwrap_err();

    assert_eq!(probes.get(), 2);
    assert!(matches!(
        outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason.contains("wake command for \"vm\" exited with exit status: 2")
    ));
    assert_eq!(events, [RunEvent::Stage(RunStage::Waking)]);
}

#[test]
fn a_wake_on_lan_error_does_not_trigger_the_wake_command_retry_probe() {
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let outcome = connect(
        "pc",
        || {
            probes.set(probes.get() + 1);
            Err::<(PowerState, ()), _>(Error::unsent("offline"))
        },
        || Err(Error::new(ErrorKind::Io, "Wake-on-LAN send failed")),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap_err();

    assert_eq!(probes.get(), 1);
    assert!(matches!(
        outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason == "Wake-on-LAN send failed"
    ));
}

#[test]
fn a_machine_wake_timeout_overrides_the_remote_default() {
    let machine = Machine::new("pc", "pc.local", "00:11:22:33:44:55").unwrap();
    assert_eq!(wake_timeout(&machine), WAKE_TIMEOUT);

    let machine = machine.with_wake_timeout_s(Some(150)).unwrap();
    assert_eq!(wake_timeout(&machine), Duration::from_secs(150));
}

#[test]
fn remote_run_rejects_reserved_place_defaults_and_v1_place_defaults_before_connecting() {
    let (_tmp, lease, mut request) = fixture();
    request.version = barge::run::RunVersion::V2;
    request
        .env_place_defaults
        .insert("BARGE_CACHE_DIR".to_owned(), "literal".to_owned());
    let error = run_remote(&lease, &request, &mut |_| {}).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage);
    assert!(error.message().contains("reserved"), "{error}");

    request.env_place_defaults.clear();
    request
        .env_place_defaults
        .insert("CARGO_HOME".to_owned(), "cache".to_owned());
    request.version = barge::run::RunVersion::V1;
    let error = run_remote(&lease, &request, &mut |_| {}).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage);
    assert!(error.message().contains("require run version 2"), "{error}");
}

struct NoPackets;

impl crate::DatagramSender for NoPackets {
    fn send_to(&self, _bytes: &[u8], _destination: std::net::SocketAddr) -> std::io::Result<usize> {
        panic!("configured wake command sent Wake-on-LAN")
    }
}

#[test]
fn a_first_probe_timeout_wakes_the_machine() {
    let sent = Cell::new(false);
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let mut events = Vec::new();
    connect(
        "pc",
        || {
            if probes.replace(probes.get() + 1) == 0 {
                Err(Error::new(ErrorKind::Unreachable, "request timed out"))
            } else {
                assert!(sent.get(), "probe retried before wake");
                Ok((PowerState::Awake, ()))
            }
        },
        || {
            assert!(!sent.replace(true), "wake was sent more than once");
            Ok(())
        },
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |event| events.push(event),
        None,
    )
    .unwrap();

    assert_eq!(probes.get(), 2);
    assert!(sent.get());
    assert!(waking_ms.is_some());
    assert_eq!(events, [RunEvent::Stage(RunStage::Waking)]);
}

#[test]
fn transport_errors_during_wake_are_retried_until_the_machine_answers() {
    let sent = Cell::new(false);
    let mut probes = 0;
    let mut waking_ms = None;
    connect(
        "pc",
        || {
            probes += 1;
            match probes {
                1 => Err(Error::unsent("offline")),
                2 | 3 => Err(Error::new(ErrorKind::Unreachable, "request timed out")),
                _ => {
                    assert!(sent.get(), "probe retried before wake");
                    Ok((PowerState::Awake, ()))
                }
            }
        },
        || {
            sent.set(true);
            Ok(())
        },
        Duration::from_secs(5),
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap();

    assert_eq!(probes, 4);
    assert!(waking_ms.is_some());
}

#[test]
fn a_daemon_refusal_during_wake_returns_immediately() {
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let outcome = connect(
        "pc",
        || {
            if probes.replace(probes.get() + 1) == 0 {
                Ok((PowerState::Asleep, ()))
            } else {
                Err(Error::refused("client is not authorized"))
            }
        },
        || Ok(()),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap_err();

    assert_eq!(probes.get(), 2);
    assert!(waking_ms.is_some());
    assert_eq!(
        outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            reason: "client is not authorized".to_owned(),
        }
    );
}

#[test]
fn a_refusal_with_a_truncated_body_is_not_retried_during_wake() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0; 1];
        while !request.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            request.push(byte[0]);
        }
        stream
            .write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 128\r\nConnection: close\r\n\r\n{\"schema\":\"barge.daemon-error/1\",\"error\":\"not_authorized\",\"message\":\"no\"}",
            )
            .unwrap();
    });
    let client = DaemonClient::at(format!("http://{address}"));
    let probes = Cell::new(0);
    let mut waking_ms = None;
    let outcome = connect(
        "pc",
        || {
            if probes.replace(probes.get() + 1) == 0 {
                Ok((PowerState::Asleep, client.clone()))
            } else {
                client.state().map(|state| (state.power, client.clone()))
            }
        },
        || Ok(()),
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |_| {},
        None,
    )
    .unwrap_err();
    server.join().unwrap();

    assert_eq!(probes.get(), 2);
    assert!(waking_ms.is_some());
    assert!(matches!(
        outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason.contains("HTTP 403")
    ));
}

#[cfg(unix)]
#[test]
fn an_unsent_host_down_probe_wakes_the_machine() {
    let sent = Cell::new(false);
    let mut probes = 0;
    let mut waking_ms = None;
    let mut events = Vec::new();
    let mut host_down = Some(Error::unsent(format!(
        "io: {} (os error {})",
        std::io::Error::from_raw_os_error(libc::EHOSTDOWN),
        libc::EHOSTDOWN
    )));
    connect(
        "pc",
        || {
            probes += 1;
            if let Some(error) = host_down.take() {
                Err(error)
            } else {
                assert!(sent.get(), "probe retried before wake");
                Ok((PowerState::Awake, ()))
            }
        },
        || {
            assert!(!sent.replace(true), "wake was sent more than once");
            Ok(())
        },
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |event| events.push(event),
        None,
    )
    .unwrap();

    assert_eq!(probes, 2);
    assert!(sent.get());
    assert!(waking_ms.is_some());
    assert_eq!(events, [RunEvent::Stage(RunStage::Waking)]);
}

#[test]
fn a_wake_deadline_returns_infrastructure_at_waking() {
    let probes = Cell::new(0);
    let sent = Cell::new(false);
    let mut waking_ms = None;
    let mut events = Vec::new();
    let outcome = connect(
        "pc",
        || {
            probes.set(probes.get() + 1);
            Err::<(PowerState, ()), _>(Error::unsent("offline"))
        },
        || {
            sent.set(true);
            Ok(())
        },
        Duration::ZERO,
        &mut waking_ms,
        &mut |event| events.push(event),
        None,
    )
    .unwrap_err();
    assert_eq!(probes.get(), 2);
    assert!(sent.get());
    assert!(waking_ms.is_some());
    assert_eq!(events, [RunEvent::Stage(RunStage::Waking)]);
    assert_eq!(
        outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            reason: "pc did not answer after wake: offline".to_owned(),
        }
    );
}

#[test]
fn cancellation_during_wake_stops_probing() {
    let cancelled = AtomicBool::new(false);
    let mut waking_ms = None;
    let mut events = Vec::new();
    let outcome = connect(
        "pc",
        || {
            assert!(!is_cancelled(Some(&cancelled)), "probed after cancellation");
            Ok((PowerState::Asleep, ()))
        },
        || {
            cancelled.store(true, Ordering::Relaxed);
            Ok(())
        },
        WAKE_TIMEOUT,
        &mut waking_ms,
        &mut |event| events.push(event),
        Some(&cancelled),
    )
    .unwrap_err();
    assert_eq!(outcome, RunOutcome::Cancelled);
    assert!(waking_ms.is_some());
    assert_eq!(events, [RunEvent::Stage(RunStage::Waking)]);
}

#[test]
fn maps_sync_and_start_failures_to_infrastructure() {
    for fake in [
        Fake {
            reject_have: true,
            ..Fake::default()
        },
        Fake {
            reject_start: true,
            ..Fake::default()
        },
    ] {
        let mut events = Vec::new();
        let result = execute_fake(&fake, &mut |event| events.push(event), None).unwrap();
        assert!(matches!(
            result.outcome,
            RunOutcome::Infrastructure {
                stage: RunStage::Syncing,
                ..
            }
        ));
        assert!(result.log.location.is_empty());
        assert_eq!(events, [RunEvent::Stage(RunStage::Syncing)]);
        assert!(fake.started.lock().unwrap().is_none());
        assert!(!fake.cancelled.load(Ordering::Relaxed));
    }
}

#[test]
fn a_woken_machine_retries_a_no_response_sync_failure_until_have_succeeds() {
    let fake = Fake {
        have_connection_failures: 1,
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);
    let mut events = Vec::new();
    let result = execute_fake_with_wake(
        &fake,
        &mut |event| events.push(event),
        None,
        Some(wake_timeout),
    )
    .unwrap();

    assert_eq!(result.outcome, RunOutcome::Exited { code: 42 });
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 2);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert!(result.waking_ms.is_some());
    assert_eq!(
        &events[..3],
        [
            RunEvent::Stage(RunStage::Syncing),
            RunEvent::Stage(RunStage::Waking),
            RunEvent::Stage(RunStage::Syncing),
        ]
    );
}

#[test]
fn a_sync_failure_after_the_deadline_reports_the_waking_readiness() {
    let fake = Fake {
        have_connection_failures: 1,
        have_delay: Duration::from_millis(20),
        ..Fake::default()
    };
    let wake_timeout = Duration::from_millis(5);
    let mut events = Vec::new();
    let result = execute_fake_with_wake(
        &fake,
        &mut |event| events.push(event),
        None,
        Some(wake_timeout),
    )
    .unwrap();

    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason == "pc did not become ready for syncing after wake: network still resuming"
    ));
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        events,
        [
            RunEvent::Stage(RunStage::Syncing),
            RunEvent::Stage(RunStage::Waking),
        ]
    );
}

#[test]
fn a_sync_retry_does_not_accept_an_awake_probe_after_the_deadline() {
    let fake = Fake {
        have_connection_failures: 1,
        probe_delay: Duration::from_millis(1_100),
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(1);
    let mut events = Vec::new();
    let result = execute_fake_with_wake(
        &fake,
        &mut |event| events.push(event),
        None,
        Some(wake_timeout),
    )
    .unwrap();

    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason == "pc did not become ready for syncing after wake: network still resuming"
    ));
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert!(fake.started.lock().unwrap().is_none());
    assert_eq!(
        events,
        [
            RunEvent::Stage(RunStage::Syncing),
            RunEvent::Stage(RunStage::Waking),
        ]
    );
}

#[test]
fn a_retry_waits_through_asleep_probes_until_the_machine_wakes() {
    let fake = Fake {
        have_connection_failures: 1,
        probe_responses: Mutex::new(VecDeque::from([
            Ok(PowerState::Asleep),
            Ok(PowerState::Awake),
        ])),
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);

    let result = execute_fake_with_wake(&fake, &mut |_| {}, None, Some(wake_timeout)).unwrap();

    assert_eq!(result.outcome, RunOutcome::Exited { code: 42 });
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 2);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 2);
}

#[test]
fn a_retry_waits_through_unsent_probe_failures_until_the_machine_answers() {
    let fake = Fake {
        have_connection_failures: 1,
        probe_responses: Mutex::new(VecDeque::from([
            Err(Error::unsent("probe still offline")),
            Ok(PowerState::Awake),
        ])),
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);

    let result = execute_fake_with_wake(&fake, &mut |_| {}, None, Some(wake_timeout)).unwrap();

    assert_eq!(result.outcome, RunOutcome::Exited { code: 42 });
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 2);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 2);
}

#[test]
fn a_retry_probe_refusal_fails_at_waking_without_retrying_sync() {
    let fake = Fake {
        have_connection_failures: 1,
        probe_responses: Mutex::new(VecDeque::from([Err(Error::refused("probe was refused"))])),
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);

    let result = execute_fake_with_wake(&fake, &mut |_| {}, None, Some(wake_timeout)).unwrap();

    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason.contains("probe was refused")
    ));
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert!(fake.started.lock().unwrap().is_none());
}

#[test]
fn cancellation_during_a_retry_wait_stops_before_the_next_sync_request() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let fake = Fake {
        have_connection_failures: 1,
        probe_responses: Mutex::new(VecDeque::from([Ok(PowerState::Asleep)])),
        cancel_after_probe: Some(Arc::clone(&cancelled)),
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);

    let result = execute_fake_with_wake(
        &fake,
        &mut |_| {},
        Some(cancelled.as_ref()),
        Some(wake_timeout),
    )
    .unwrap();

    assert_eq!(result.outcome, RunOutcome::Cancelled);
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert!(fake.started.lock().unwrap().is_none());
}

#[test]
fn a_woken_machine_retries_a_no_response_upload_failure_with_the_same_request_id() {
    let fake = Fake {
        missing_base: true,
        upload_connection_failures: 1,
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);
    let mut events = Vec::new();

    let result = execute_fake_with_wake(
        &fake,
        &mut |event| events.push(event),
        None,
        Some(wake_timeout),
    )
    .unwrap();

    assert_eq!(result.outcome, RunOutcome::Exited { code: 42 });
    assert_eq!(fake.upload_calls.load(Ordering::Relaxed), 2);
    let request_ids = fake.upload_request_ids.lock().unwrap();
    assert_eq!(request_ids.len(), 2);
    assert_eq!(request_ids[0], request_ids[1]);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert!(fake.started.lock().unwrap().is_some());
    assert_eq!(
        &events[..3],
        [
            RunEvent::Stage(RunStage::Syncing),
            RunEvent::Stage(RunStage::Waking),
            RunEvent::Stage(RunStage::Syncing),
        ]
    );
}

#[test]
fn a_woken_machine_retries_a_no_response_archive_upload_failure() {
    let (tmp, lease, mut request) = fixture();
    let archive = tmp.path().join("source.tar");
    std::fs::write(&archive, b"tree archive").unwrap();
    request.source.bundle = None;
    request.source.archive = Some(archive);
    let fake = Fake {
        missing_base: true,
        upload_connection_failures: 1,
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);
    let result = execute(
        &fake,
        &lease,
        &request,
        initial_result(&lease, &request, None),
        Some(WakeWindow::with_clock(wake_timeout, &fake.clock)),
        &mut |_| {},
        None,
    )
    .unwrap();

    assert_eq!(result.outcome, RunOutcome::Exited { code: 42 });
    assert_eq!(fake.upload_calls.load(Ordering::Relaxed), 2);
    assert_eq!(fake.archive_upload_calls.load(Ordering::Relaxed), 2);
    let request_ids = fake.upload_request_ids.lock().unwrap();
    assert_eq!(request_ids.len(), 2);
    assert_eq!(request_ids[0], request_ids[1]);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert_eq!(result.source_mode, Some(RunSourceMode::Archive));
}

#[test]
fn a_woken_machine_returns_unreachable_when_sync_never_recovers_in_the_window() {
    let fake = Fake {
        have_connection_failures: usize::MAX,
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(1);
    let mut events = Vec::new();
    let result = execute_fake_with_wake(
        &fake,
        &mut |event| events.push(event),
        None,
        Some(wake_timeout),
    )
    .unwrap();

    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ref reason,
        } if reason.contains("did not become ready for syncing after wake")
    ));
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 2);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 1);
    assert!(fake.started.lock().unwrap().is_none());
    assert!(result.waking_ms.is_some());
    assert_eq!(
        &events[..3],
        [
            RunEvent::Stage(RunStage::Syncing),
            RunEvent::Stage(RunStage::Waking),
            RunEvent::Stage(RunStage::Syncing),
        ]
    );
}

#[test]
fn a_sync_error_after_a_response_is_not_retried() {
    let fake = Fake {
        have_response_failures: 1,
        ..Fake::default()
    };
    let wake_timeout = Duration::from_secs(5);
    let result = execute_fake_with_wake(&fake, &mut |_| {}, None, Some(wake_timeout)).unwrap();

    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Syncing,
            ref reason,
        } if reason.contains("have response was interrupted")
    ));
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 0);
    assert!(fake.started.lock().unwrap().is_none());
}

#[test]
fn an_already_awake_machine_does_not_retry_a_sync_transport_failure() {
    let fake = Fake {
        have_connection_failures: 1,
        ..Fake::default()
    };
    let result = execute_fake(&fake, &mut |_| {}, None).unwrap();

    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Syncing,
            ..
        }
    ));
    assert_eq!(fake.have_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fake.probe_calls.load(Ordering::Relaxed), 0);
    assert!(fake.started.lock().unwrap().is_none());
}

#[test]
fn fetching_logs_routes_by_machine_and_verifies_the_response() {
    let bytes = b"stdout\0\xff";
    let path = "/v1/runs/logs/test-run";
    let reference = LogRef {
        digest: digest(bytes),
        location: format!("barge://build.pc{path}"),
    };
    let response = RunLogResponse::new(
        LogRef {
            digest: reference.digest.clone(),
            location: path.to_owned(),
        },
        base64::encode(bytes),
    );
    let fetch = |response| {
        fetch_verified_log(&reference, |machine, requested| {
            assert_eq!(machine, "build.pc");
            assert_eq!(requested, path);
            Ok(response)
        })
    };
    assert_eq!(fetch(response.clone()).unwrap(), bytes);

    let mut wrong_location = response.clone();
    wrong_location.log.location = "/v1/runs/logs/other-run".to_owned();
    let mut wrong_digest = response.clone();
    wrong_digest.log.digest = digest(b"other log");
    let mut wrong_bytes = response;
    wrong_bytes.content_base64 = base64::encode(b"other log");
    for mismatch in [wrong_location, wrong_digest, wrong_bytes] {
        assert_eq!(fetch(mismatch).unwrap_err().kind(), ErrorKind::UnknownState);
    }
}

#[test]
fn malformed_log_references_never_reach_the_transport() {
    let digest = digest(b"log");
    for (location, hash) in [
        ("https://pc/v1/runs/logs/id", digest.as_str()),
        ("barge:///v1/runs/logs/id", digest.as_str()),
        ("barge://pc/v1/runs/logs/../id", digest.as_str()),
        ("barge://pc/v1/runs/logs/id", "sha256:broken"),
    ] {
        let error = fetch_verified_log(
            &LogRef {
                location: location.to_owned(),
                digest: hash.to_owned(),
            },
            |_, _| panic!("malformed reference was sent to the transport"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage);
    }
}

#[test]
fn forwards_the_v2_phase_options_to_the_daemon() {
    use barge::run::RunVersion;
    let (_tmp, lease, mut request) = fixture();
    request.version = RunVersion::V2;
    request.prepare = Some(vec!["fetch".into(), "--locked".into()]);
    request.command_offline = true;
    let fake = Fake::default();
    execute(
        &fake,
        &lease,
        &request,
        initial_result(&lease, &request, None),
        None,
        &mut |_| {},
        None,
    )
    .unwrap();
    let start = fake.started.lock().unwrap();
    let start = start.as_ref().unwrap();
    assert_eq!(start.version, RunVersion::V2);
    assert_eq!(start.prepare, request.prepare);
    assert!(start.command_offline);
}

#[test]
fn preserves_remote_stages_raw_output_and_command_exit() {
    let mut events = Vec::new();
    let result = execute_fake(&Fake::default(), &mut |event| events.push(event), None).unwrap();
    assert_eq!(result.outcome, RunOutcome::Exited { code: 42 });
    assert_eq!(
        events,
        [
            RunEvent::Stage(RunStage::Syncing),
            RunEvent::Stage(RunStage::Toolchain),
            RunEvent::Stage(RunStage::Running),
            RunEvent::Output {
                stream: RunOutputStream::Stdout,
                data: b"stdout\xff".to_vec()
            },
        ]
    );
    let failed = execute_fake(
        &Fake {
            toolchain_failure: true,
            ..Fake::default()
        },
        &mut |_| {},
        None,
    )
    .unwrap();
    assert!(matches!(
        failed.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Toolchain,
            ..
        }
    ));
}

#[test]
fn reconciles_lost_start_and_stream_without_starting_twice() {
    let fake = Fake {
        lose_start: true,
        lose_stream: true,
        ..Fake::default()
    };
    assert_eq!(
        execute_fake(&fake, &mut |_| {}, None).unwrap().outcome,
        RunOutcome::Exited { code: 42 }
    );
    assert!(!fake.cancelled.load(Ordering::Relaxed));

    let flag = AtomicBool::new(false);
    for cancelled in [None, Some(&flag)] {
        let unknown = Fake {
            lose_stream: true,
            lose_result: true,
            ..Fake::default()
        };
        let error = execute_fake(&unknown, &mut |_| {}, cancelled).unwrap_err();
        assert!(error.message().contains("outcome of remote run"));
        assert_eq!(unknown.cancel_calls.load(Ordering::Relaxed), 0);
    }
}

#[test]
fn cancels_on_unwind_or_a_flag_after_start() {
    let fake = Fake::default();
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute_fake(
            &fake,
            &mut |event| {
                if matches!(event, RunEvent::Stage(RunStage::Running)) {
                    panic!("caller dropped its run");
                }
            },
            None,
        )
    }));
    assert!(unwind.is_err());
    assert!(fake.cancelled.load(Ordering::Relaxed));

    let (sent, wait) = mpsc::sync_channel(1);
    let (started, stream_started) = mpsc::sync_channel(1);
    let quiet = Fake {
        silent: Some((sent, Mutex::new(wait))),
        stream_started: Some(started),
        ..Fake::default()
    };
    let flag = AtomicBool::new(false);
    let active = ActiveRun {
        transport: &quiet,
        endpoints: RunStartResponse::new("quiet"),
        armed: false,
    };
    quiet.started.lock().unwrap().replace(RunStartRequest::new(
        "quiet",
        REPO,
        BASE,
        BASE,
        vec!["test".to_owned()],
        Default::default(),
        1,
        0,
        RunOwner::Checkout(PathBuf::from("/")),
    ));
    std::thread::scope(|scope| {
        let flag = &flag;
        scope.spawn(move || {
            stream_started.recv_timeout(Duration::from_secs(5)).unwrap();
            flag.store(true, Ordering::Relaxed);
        });
        assert_eq!(
            active
                .finish(Duration::from_secs(5), true, None, &mut |_| {}, Some(flag))
                .unwrap()
                .outcome,
            RunOutcome::Cancelled
        );
    });
}

#[test]
fn cancelled_lost_stream_attempts_cancel_once_before_result() {
    let fake = Fake {
        lose_stream: true,
        lose_result: true,
        require_cancel_before_result: true,
        ..Fake::default()
    };
    let flag = AtomicBool::new(true);
    let active = ActiveRun {
        transport: &fake,
        endpoints: RunStartResponse::new("quiet"),
        armed: false,
    };
    let error = active
        .finish(Duration::from_secs(1), true, None, &mut |_| {}, Some(&flag))
        .unwrap_err();
    assert!(error.message().contains("unconfirmed"));
    assert_eq!(fake.cancel_calls.load(Ordering::Relaxed), 1);
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn bundles_exact_cold_and_incremental_ranges_without_changing_checkout_refs() {
    let origin = tempfile::tempdir().unwrap();
    let mirror = tempfile::tempdir().unwrap();
    git(origin.path(), &["init", "--quiet"]);
    git(origin.path(), &["config", "user.name", "Barge"]);
    git(
        origin.path(),
        &["config", "user.email", "barge@example.test"],
    );
    git(origin.path(), &["config", "commit.gpgsign", "false"]);
    let commit = |text: &str| {
        writeln!(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(origin.path().join("source"))
                .unwrap(),
            "{text}"
        )
        .unwrap();
        git(origin.path(), &["add", "source"]);
        git(origin.path(), &["commit", "-qm", text]);
        git(origin.path(), &["rev-parse", "HEAD"])
    };
    let first = commit("first");
    let second = commit("second");
    commit("third");
    let refs = git(origin.path(), &["show-ref"]);
    let mut source = RunSource {
        repo: REPO.to_owned(),
        base: first.clone(),
        tree: String::new(),
        bundle: None,
        archive: None,
        patch: None,
    };
    let prepare =
        |source: &RunSource| Source::prepare(source, || Ok(origin.path().to_owned())).unwrap();
    let cold = bundle_bytes(prepare(&source).upload(&[], None, None).unwrap());
    git(mirror.path(), &["init", "--bare", "--quiet"]);
    std::fs::write(mirror.path().join("cold.bundle"), &cold).unwrap();
    assert!(git(mirror.path(), &["bundle", "unbundle", "cold.bundle"]).starts_with(&first));
    git(mirror.path(), &["update-ref", "refs/heads/base", &first]);

    source.base = second.clone();
    let prepared = prepare(&source);
    assert_eq!(prepared.commits, [second.clone(), first.clone()]);
    let warm = bundle_bytes(
        prepared
            .upload(std::slice::from_ref(&first), None, None)
            .unwrap(),
    );
    assert!(String::from_utf8_lossy(&warm).contains(&format!("-{first} first")));
    std::fs::write(mirror.path().join("warm.bundle"), &warm).unwrap();
    assert!(git(mirror.path(), &["bundle", "unbundle", "warm.bundle"]).starts_with(&second));
    let same = prepare(&source).upload(&[second], None, None).unwrap();
    assert!(same.source.is_none());
    assert_eq!(git(origin.path(), &["show-ref"]), refs);
}

#[test]
fn declared_outputs_reach_the_start_request_and_invalid_ones_stop_before_contact() {
    let (_tmp, lease, mut request) = fixture();
    request.outputs = vec![OutputSpec {
        path: "app.bin".to_owned(),
        max_bytes: 64,
    }];
    request.outputs_max_bytes = Some(64);
    let fake = Fake::default();
    execute(
        &fake,
        &lease,
        &request,
        initial_result(&lease, &request, None),
        None,
        &mut |_| {},
        None,
    )
    .unwrap();
    let started = fake.started.lock().unwrap().clone().unwrap();
    assert_eq!(started.outputs, request.outputs);
    assert_eq!(started.outputs_max_bytes, Some(64));

    // No total cap for declared outputs: refused as usage, before any contact.
    request.outputs_max_bytes = None;
    let error = run_remote(&lease, &request, &mut |_| {}).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage);
    assert_eq!(
        initial_result(&lease, &request, None).outputs,
        missing_outputs(&request.outputs)
    );
}

fn output_record(bytes: &[u8]) -> OutputRecord {
    OutputRecord {
        path: "app.bin".to_owned(),
        status: OutputStatus::Collected,
        bytes: Some(bytes.len() as u64),
        sha256: Some(digest(bytes)),
    }
}

fn file(bytes: &[u8], length: u64, sha256: String) -> Result<RunFile> {
    Ok(RunFile {
        length,
        sha256,
        body: Box::new(std::io::Cursor::new(bytes.to_vec())),
    })
}

fn output_ref() -> LogRef {
    LogRef {
        digest: digest(b"stdout"),
        location: format!("barge://pc{LOG_PATH}run-1"),
    }
}

#[test]
fn a_collected_output_is_fetched_by_index_or_path_and_verified() {
    let bytes = b"binary\0\xff payload".repeat(1000);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("app.bin");
    let record = output_record(&bytes);
    let finished = |outputs: Vec<OutputRecord>| {
        let mut result = final_result_shell();
        result.outputs = outputs;
        Ok(RunFinishResponse::new("run-1", result))
    };

    let fetched = fetch_verified_output(
        &output_ref(),
        OutputSelector::Index(0),
        &dest,
        |_, _| panic!("an index selection needs no run result"),
        |machine, path| {
            assert_eq!(machine, "pc");
            assert_eq!(path, "/v1/runs/outputs/run-1/0");
            file(&bytes, bytes.len() as u64, digest(&bytes))
        },
    )
    .unwrap();
    assert_eq!(fetched.index, 0);
    assert_eq!(fetched.sha256, digest(&bytes));
    assert_eq!(std::fs::read(&dest).unwrap(), bytes);
    std::fs::remove_file(&dest).unwrap();

    let by_path = fetch_verified_output(
        &output_ref(),
        OutputSelector::Path("app.bin"),
        &dest,
        |_, path| {
            assert_eq!(path, "/v1/runs/run-1/result");
            finished(vec![record.clone()])
        },
        |_, path| {
            assert_eq!(path, "/v1/runs/outputs/run-1/0");
            file(&bytes, bytes.len() as u64, digest(&bytes))
        },
    )
    .unwrap();
    assert_eq!(by_path.index, 0);
    assert_eq!(std::fs::read(&dest).unwrap(), bytes);
}

#[test]
fn a_corrupt_or_truncated_output_never_appears_at_dest() {
    let bytes = b"0123456789".repeat(100);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("app.bin");
    let good = digest(&bytes);
    let cases: [(&str, RunFile); 4] = [
        (
            "truncated stream",
            RunFile {
                length: bytes.len() as u64,
                sha256: good.clone(),
                body: Box::new(std::io::Cursor::new(bytes[..500].to_vec())),
            },
        ),
        (
            "stream past its recorded size",
            RunFile {
                length: 500,
                sha256: good.clone(),
                body: Box::new(std::io::Cursor::new(bytes.clone())),
            },
        ),
        (
            "bytes that do not match the digest",
            RunFile {
                length: bytes.len() as u64,
                sha256: digest(b"something else"),
                body: Box::new(std::io::Cursor::new(
                    bytes.iter().map(|b| b ^ 1).collect::<Vec<u8>>(),
                )),
            },
        ),
        (
            "a read that fails mid-stream",
            RunFile {
                length: bytes.len() as u64,
                sha256: good.clone(),
                body: Box::new(FailingReader),
            },
        ),
    ];
    for (case, file) in cases {
        let error = fetch_verified_output(
            &output_ref(),
            OutputSelector::Index(0),
            &dest,
            |_, _| unreachable!(),
            |_, _| Ok(file),
        )
        .unwrap_err();
        assert!(
            matches!(
                error.kind(),
                ErrorKind::UnknownState | ErrorKind::Unreachable
            ),
            "{case}: {error}"
        );
        assert!(!dest.exists(), "{case} left a file at dest");
        let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 0, "{case} left a temporary file");
    }
}

/// A body that fails after its first chunk, as a dropped connection does.
struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("connection reset"))
    }
}

#[test]
fn output_records_that_disagree_or_were_not_collected_are_refused() {
    let bytes = b"payload";
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("app.bin");
    let mut too_big = output_record(bytes);
    too_big.bytes = Some(99);
    let mut missing = output_record(bytes);
    missing.status = OutputStatus::Missing;
    missing.bytes = None;
    missing.sha256 = None;

    for (record, expected) in [
        (too_big, ErrorKind::UnknownState),
        (missing, ErrorKind::NotFound),
    ] {
        let error = fetch_verified_output(
            &output_ref(),
            OutputSelector::Path("app.bin"),
            &dest,
            |_, _| {
                let mut result = final_result_shell();
                result.outputs = vec![record.clone()];
                Ok(RunFinishResponse::new("run-1", result))
            },
            |_, _| file(bytes, bytes.len() as u64, digest(bytes)),
        )
        .unwrap_err();
        assert_eq!(error.kind(), expected, "{error}");
    }

    let error = fetch_verified_output(
        &output_ref(),
        OutputSelector::Path("other.bin"),
        &dest,
        |_, _| {
            let mut result = final_result_shell();
            result.outputs = vec![output_record(bytes)];
            Ok(RunFinishResponse::new("run-1", result))
        },
        |_, _| panic!("an undeclared path is never fetched"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage);
    assert!(!dest.exists());
}

#[test]
fn malformed_output_references_never_reach_the_transport() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("app.bin");
    let digest = digest(b"log");
    let error = fetch_verified_output(
        &LogRef {
            location: "barge://pc/v1/runs/logs/../id".to_owned(),
            digest,
        },
        OutputSelector::Index(0),
        &dest,
        |_, _| panic!("malformed reference was sent to the transport"),
        |_, _| panic!("malformed reference was sent to the transport"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage);
}

/// A run result with no outputs, for tests to fill in.
fn final_result_shell() -> RunResult {
    RunResult {
        machine: "pc".to_owned(),
        platform: barge::run::Platform {
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
        },
        repo: REPO.to_owned(),
        base: BASE.to_owned(),
        tree: BASE.to_owned(),
        patch_digest: None,
        toolchain: None,
        command: vec!["test".to_owned()],
        cwd: None,
        started_ms: 1,
        finished_ms: 2,
        waking_ms: None,
        failed_stage: None,
        outcome: RunOutcome::Exited { code: 0 },
        log: output_ref(),
        area: None,
        outputs: Vec::new(),
        source_mode: None,
        image: None,
        mode: None,
        labels: Vec::new(),
    }
}

// Exercise the real HTTP reader with a short idle limit. The fake supplies the
// final-result endpoint so these cases isolate stream loss and recovery.
struct StreamTransport {
    client: DaemonClient,
    fake: Fake,
    idle: Duration,
}

impl Transport for StreamTransport {
    fn probe(&self) -> Result<PowerState> {
        self.fake.probe()
    }

    fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse> {
        self.fake.have(request)
    }
    fn upload(&self, request: &RunUploadRequest) -> Result<RunUploadResponse> {
        self.fake.upload(request)
    }
    fn start(&self, request: &RunStartRequest) -> Result<bool> {
        self.fake.start(request)
    }
    fn stream(
        &self,
        path: &str,
        timeout: Duration,
        idle: Option<Duration>,
        events: &mut dyn FnMut(RunStreamEvent) -> Result<bool>,
    ) -> Result<()> {
        self.client
            .run_stream(path, timeout, idle.map(|_| self.idle), events)
    }
    fn result(&self, path: &str) -> Result<RunFinishResponse> {
        self.fake.result(path)
    }
    fn cancel(&self, id: &str) {
        self.fake.cancel(id);
    }
}

#[test]
fn http_stream_idle_recovery_and_compatibility() {
    use std::net::TcpListener;
    use std::time::Instant;

    for (keepalive, pulses, lose_result) in [
        (true, false, false),
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let (_tmp, lease, request) = fixture();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let fake = Fake {
            lose_result,
            ..Fake::default()
        };
        let start = RunStartRequest::new(
            "quiet",
            REPO,
            BASE,
            BASE,
            request.command.clone(),
            request.env.clone(),
            1000,
            lease.slot(),
            request.owner.clone(),
        );
        fake.start(&start).unwrap();
        let final_event = RunStreamEvent::new(
            9,
            2,
            RunStreamEventKind::Finished {
                result: Box::new(fake.final_result(RunOutcome::Exited { code: 0 }).result),
            },
        );
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut buffer = [0; 2048];
            let _ = socket.read(&mut buffer).unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nConnection: close\r\n\r\n").unwrap();
            for seq in 1..=10 {
                std::thread::sleep(Duration::from_millis(45));
                if pulses {
                    let event = RunStreamEvent::new(
                        seq,
                        1,
                        RunStreamEventKind::Stage {
                            stage: RunStage::Syncing,
                        },
                    );
                    if writeln!(socket, "{}", serde_json::to_string(&event).unwrap()).is_err() {
                        return;
                    }
                }
            }
            let _ = writeln!(socket, "{}", serde_json::to_string(&final_event).unwrap());
        });
        let transport = StreamTransport {
            client: DaemonClient::at(format!("http://{address}")),
            fake,
            idle: Duration::from_millis(300),
        };
        let mut active = ActiveRun::new(&transport, "quiet");
        let before = Instant::now();
        let result = active.finish(Duration::from_secs(3), keepalive, None, &mut |_| {}, None);
        let elapsed = before.elapsed();
        active.armed = false;
        if lose_result {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("outcome of remote run quiet is unconfirmed"),
                "{error}"
            );
            assert!(error.contains("connection lost"), "{error}");
        } else {
            let expected = if keepalive && !pulses { 42 } else { 0 };
            assert_eq!(
                result.unwrap().outcome,
                RunOutcome::Exited { code: expected }
            );
        }
        if keepalive && !pulses {
            assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        }
        server.join().unwrap();
    }
}

fn bundle_bytes(upload: Upload) -> Vec<u8> {
    let Some(Payload::Bundle(file)) = upload.source else {
        panic!("expected a legacy bundle");
    };
    file.into_bytes().unwrap()
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "--quiet", "-b", "main"]);
    git(dir, &["config", "user.name", "Barge"]);
    git(dir, &["config", "user.email", "barge@example.test"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
}

fn commit_file(dir: &Path, name: &str, contents: &str, message: &str) -> String {
    std::fs::write(dir.join(name), contents).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "-qm", message]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn shallow_checkout_bundles_when_mirror_has_boundary_or_descendant_and_archives_when_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let shallow = tmp.path().join("shallow");
    let mirror = tmp.path().join("mirror.git");
    std::fs::create_dir_all(&origin).unwrap();
    init_git_repo(&origin);

    let _c1 = commit_file(&origin, "base.txt", "v1\n", "c1");
    let c2 = commit_file(&origin, "base.txt", "v2\n", "c2");

    let origin_url = format!("file://{}", origin.display());
    let clone = Command::new("git")
        .args(["clone", "--depth", "1", &origin_url])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(
        clone.status.success(),
        "{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    git(&shallow, &["config", "user.name", "Barge"]);
    git(&shallow, &["config", "user.email", "barge@example.test"]);
    git(&shallow, &["config", "commit.gpgsign", "false"]);
    assert_eq!(
        git(&shallow, &["rev-parse", "--is-shallow-repository"]),
        "true"
    );

    let c3 = commit_file(&shallow, "local.txt", "local\n", "c3");
    let c4 = commit_file(&shallow, "more.txt", "more\n", "c4");
    std::fs::write(shallow.join("local.txt"), "dirty\n").unwrap();
    let patch_path = tmp.path().join("dirty.patch");
    let patch_out = Command::new("git")
        .current_dir(&shallow)
        .args(["diff", "--binary", &c4])
        .output()
        .unwrap();
    assert!(patch_out.status.success());
    std::fs::write(&patch_path, &patch_out.stdout).unwrap();

    let source = RunSource {
        repo: REPO.to_owned(),
        base: c4.clone(),
        tree: String::new(),
        bundle: None,
        archive: None,
        patch: Some(patch_path.clone()),
    };

    // 1. Mirror knows the shallow boundary (c2): produces a boundary bundle.
    let prepared = Source::prepare(&source, || Ok(shallow.clone())).unwrap();
    assert_eq!(prepared.commits, vec![c4.clone(), c3.clone(), c2.clone()]);
    let upload = prepared
        .upload(std::slice::from_ref(&c2), Some(&patch_path), None)
        .unwrap();
    assert_eq!(upload.patch, patch_out.stdout);
    let upload_bundle = bundle_bytes(upload);
    assert!(!upload_bundle.is_empty());

    // Confirm barged's bundle verify/unbundle accepts the boundary bundle on a mirror holding c2.
    git(
        tmp.path(),
        &["init", "--bare", "--quiet", mirror.to_str().unwrap()],
    );
    let seed_bundle = tmp.path().join("seed.bundle");
    git(
        &origin,
        &[
            "bundle",
            "create",
            seed_bundle.to_str().unwrap(),
            "refs/heads/main",
        ],
    );
    git(
        &mirror,
        &["bundle", "unbundle", seed_bundle.to_str().unwrap()],
    );
    git(
        &mirror,
        &["update-ref", &format!("refs/barge-uploads/{c2}"), &c2],
    );
    let inc_bundle = tmp.path().join("inc.bundle");
    std::fs::write(&inc_bundle, &upload_bundle).unwrap();
    git(&mirror, &["bundle", "verify", inc_bundle.to_str().unwrap()]);
    assert!(git(
        &mirror,
        &["bundle", "unbundle", inc_bundle.to_str().unwrap()]
    )
    .starts_with(&c4));

    // 2. Boundary (c2) is an ancestor of a commit the mirror has (c3): still bundles.
    let upload_desc = Source::prepare(&source, || Ok(shallow.clone()))
        .unwrap()
        .upload(std::slice::from_ref(&c3), None, None)
        .unwrap();
    assert!(!bundle_bytes(upload_desc).is_empty());

    // 3. Empty mirror: falls back to tree archive + patch.
    let upload_archive = Source::prepare(&source, || Ok(shallow.clone()))
        .unwrap()
        .upload(&[], Some(&patch_path), None)
        .unwrap();
    assert!(matches!(upload_archive.source, Some(Payload::Archive(file)) if file.bytes > 0));
    assert_eq!(upload_archive.patch, patch_out.stdout);

    // 4. Mirror already has base: neither bundle nor archive is uploaded.
    let upload_have_base = Source::prepare(&source, || Ok(shallow.clone()))
        .unwrap()
        .upload(&[c4], Some(&patch_path), None)
        .unwrap();
    assert!(upload_have_base.source.is_none());
    assert_eq!(upload_have_base.patch, patch_out.stdout);
}

#[test]
fn shallow_archive_over_size_limit_is_refused_before_upload() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let shallow = tmp.path().join("shallow");
    std::fs::create_dir_all(&origin).unwrap();
    init_git_repo(&origin);
    let payload = "x".repeat(32 * 1024);
    let _c1 = commit_file(&origin, "big.txt", &payload, "big");

    let origin_url = format!("file://{}", origin.display());
    let clone = Command::new("git")
        .args(["clone", "--depth", "1", &origin_url])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(clone.status.success());
    let base = git(&shallow, &["rev-parse", "HEAD"]);

    let source = RunSource {
        repo: REPO.to_owned(),
        base,
        tree: String::new(),
        bundle: None,
        archive: None,
        patch: None,
    };
    let prepared = Source::prepare(&source, || Ok(shallow.clone())).unwrap();
    let error = prepared
        .upload_with_limit(&[], None, 1024, None)
        .err()
        .expect("archive over limit must fail");
    assert_eq!(error.kind(), ErrorKind::Refused);
    assert!(
        error.message().contains("exceed the upload size limit"),
        "{error}"
    );
}

#[test]
fn older_daemon_refusing_archive_field_reports_syncing_infrastructure_error() {
    struct OldDaemon;
    impl Transport for OldDaemon {
        fn probe(&self) -> Result<PowerState> {
            Ok(PowerState::Awake)
        }
        fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse> {
            Ok(RunHaveResponse::new(&request.repo, Vec::new()))
        }
        fn upload(&self, request: &RunUploadRequest) -> Result<RunUploadResponse> {
            assert!(request.archive_base64.is_some());
            Err(Error::refused(
                "barged at http://127.0.0.1:9777 refused (HTTP 400): the request body is not a valid document: unknown field `archive_base64`",
            ))
        }
        fn start(&self, _: &RunStartRequest) -> Result<bool> {
            panic!("start must not run after refused archive upload")
        }
        fn stream(
            &self,
            _: &str,
            _: Duration,
            _: Option<Duration>,
            _: &mut dyn FnMut(RunStreamEvent) -> Result<bool>,
        ) -> Result<()> {
            unreachable!()
        }
        fn result(&self, _: &str) -> Result<RunFinishResponse> {
            unreachable!()
        }
        fn cancel(&self, _: &str) {}
    }

    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let shallow = tmp.path().join("shallow");
    std::fs::create_dir_all(&origin).unwrap();
    init_git_repo(&origin);
    let _c1 = commit_file(&origin, "a.txt", "hello\n", "c1");
    let origin_url = format!("file://{}", origin.display());
    assert!(Command::new("git")
        .args(["clone", "--depth", "1", &origin_url])
        .arg(&shallow)
        .output()
        .unwrap()
        .status
        .success());
    let base = git(&shallow, &["rev-parse", "HEAD"]);
    let tree = git(&shallow, &["write-tree"]);

    let (_fixture_tmp, lease, mut request) = fixture();
    request.source = RunSource {
        repo: REPO.to_owned(),
        base,
        tree,
        bundle: None,
        archive: None,
        patch: None,
    };
    request.owner = RunOwner::Checkout(shallow);
    let result = execute(
        &OldDaemon,
        &lease,
        &request,
        initial_result(&lease, &request, None),
        None,
        &mut |_| {},
        None,
    )
    .unwrap();
    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Syncing,
            ref reason,
        } if reason.contains("does not support tree archive uploads")
    ));
}

#[test]
fn run_source_rejects_both_bundle_and_archive() {
    let source = RunSource {
        repo: REPO.to_owned(),
        base: BASE.to_owned(),
        tree: BASE.to_owned(),
        bundle: Some(PathBuf::from("a.bundle")),
        archive: Some(PathBuf::from("b.tar")),
        patch: None,
    };
    let error = Source::prepare(&source, || unreachable!())
        .err()
        .expect("both bundle and archive must fail");
    assert_eq!(error.kind(), ErrorKind::Usage);
}

#[test]
fn initiator_relay_handler_enforces_host_and_phase_policy_seals_and_audits_without_values() {
    use crate::{unseal_json, KeyPair, RelayedGitCredential};
    use barge::run::RunPhase;
    use zeroize::Zeroizing;

    struct StubFiller {
        calls: Mutex<usize>,
        secret: String,
    }
    impl GitCredentialFiller for StubFiller {
        fn fill(
            &self,
            _protocol: &str,
            _host: &str,
            _path: Option<&str>,
        ) -> Result<Option<RelayedGitCredential>> {
            *self.calls.lock().unwrap() += 1;
            Ok(Some(RelayedGitCredential {
                username: Zeroizing::new("x-access-token".into()),
                password: Zeroizing::new(self.secret.clone()),
            }))
        }
    }

    let daemon_key = KeyPair::generate().unwrap();
    let policy = EffectiveGitRelay::resolve(
        None,
        Some(RunMode::Managed),
        "ssh://git@git.internal.example/org/app.git",
    );
    let filler = StubFiller {
        calls: Mutex::new(0),
        secret: "INITIATOR_RELAY_SENTINEL_404".into(),
    };
    let audit_lines = Mutex::new(Vec::<String>::new());
    let audit = |line: &str| audit_lines.lock().unwrap().push(line.to_owned());

    let ctx = RelayContext {
        run_id: "run-99",
        machine_id: "mid-99",
        request_digest: "sha256:deadbeef",
        sealing_public_key: daemon_key.public_key_bytes(),
        policy: &policy,
        filler: &filler,
        audit: &audit,
    };

    // 1. Disallowed host is refused without calling git credential fill.
    let refused_host = ctx.handle(
        "cred-1".into(),
        RunPhase::Prepare,
        "https",
        "evil.example",
        Some("org/repo.git"),
    );
    assert!(refused_host.sealed.is_none());
    assert!(refused_host.refused_reason.is_some());
    assert_eq!(*filler.calls.lock().unwrap(), 0);

    // 2. Command phase is refused by default prepare-only policy.
    let refused_phase = ctx.handle(
        "cred-2".into(),
        RunPhase::Command,
        "https",
        "github.com",
        Some("org/repo.git"),
    );
    assert!(refused_phase.sealed.is_none());
    assert_eq!(*filler.calls.lock().unwrap(), 0);

    // 3. An unlisted repository on an allowed host is refused.
    for path in [Some("inflatable-cookie/praxis.git"), None] {
        let unlisted = ctx.handle(
            "cred-unlisted".into(),
            RunPhase::Prepare,
            "https",
            "git.internal.example",
            path,
        );
        assert!(unlisted.sealed.is_none(), "{path:?}");
        assert_eq!(
            unlisted.refused_reason.as_deref(),
            Some("repository is not declared by this run")
        );
    }
    assert_eq!(*filler.calls.lock().unwrap(), 0);

    // 4. The source repository in prepare calls filler, seals with binding, and audits without value.
    let allowed = ctx.handle(
        "cred-3".into(),
        RunPhase::Prepare,
        "https",
        "git.internal.example",
        Some("org/app.git"),
    );
    assert_eq!(*filler.calls.lock().unwrap(), 1);
    let sealed = allowed.sealed.expect("sealed credential");
    let purpose = git_relay_seal_purpose("cred-3");
    let opened: RelayedGitCredential = unseal_json(
        &daemon_key,
        &SealContext {
            purpose: &purpose,
            run_id: "run-99",
            machine_id: "mid-99",
            request_digest: "sha256:deadbeef",
        },
        &sealed,
    )
    .unwrap();
    assert_eq!(opened.username.as_str(), "x-access-token");
    assert_eq!(opened.password.as_str(), "INITIATOR_RELAY_SENTINEL_404");

    let logs = audit_lines.lock().unwrap().join("\n");
    assert!(logs.contains("decision=refused"), "{logs}");
    assert!(logs.contains("decision=allowed"), "{logs}");
    assert!(!logs.contains("INITIATOR_RELAY_SENTINEL_404"), "{logs}");
}

#[test]
fn run_validates_daemon_identity_and_capabilities_before_sync() {
    for (pinned, signed, sealing_key, reason, stage) in [
        (true, true, "11", "submodule support", RunStage::Syncing),
        (
            true,
            true,
            "22",
            "sealing key differs",
            RunStage::Connecting,
        ),
        (
            true,
            false,
            "22",
            "missing or invalid daemon response authentication",
            RunStage::Connecting,
        ),
        (
            false,
            false,
            "22",
            "remote runs require a paired daemon with signed responses",
            RunStage::Connecting,
        ),
    ] {
        check_run_refusal_before_sync(pinned, signed, sealing_key, reason, stage);
    }
}

fn fixture_mac(request: &str) -> auth::ResponseMac {
    #[allow(clippy::unwrap_used)]
    let signature = request
        .lines()
        .find_map(|line| line.strip_prefix("x-barge-signature: "))
        .unwrap();
    auth::ResponseMac::new(&[7; 32], signature)
}

fn signed_json_response(request: &str, status: u16, body: &str) -> String {
    #[allow(clippy::unwrap_used)]
    let tag = fixture_mac(request)
        .sign(status, "json", body.as_bytes())
        .unwrap();
    format!("HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{}: {tag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", auth::RESPONSE_SIGNATURE, body.len())
}

#[allow(clippy::unwrap_used, clippy::panic)]
fn check_run_refusal_before_sync(
    pinned: bool,
    signed: bool,
    sealing_key: &'static str,
    expected_reason: &str,
    expected_stage: RunStage,
) {
    use crate::{Machine, Registry};
    use barge::run::{RunVersion, SubmoduleMode};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let paths_srv = Arc::clone(&paths);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if req.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let first_line = String::from_utf8_lossy(&req)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    paths_srv.lock().unwrap().push(first_line);
                    let body = serde_json::json!({
                        "schema": "barge.machine-state/2", "power": "awake", "observed_at_unix_ms": 42,
                        "machine_id": "mid-old", "mode": "managed",
                        "sealing_public_key": sealing_key.repeat(32),
                    }).to_string();
                    let resp = if signed {
                        signed_json_response(&String::from_utf8_lossy(&req), 200, &body)
                    } else {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    };
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let account = tmp.path().join("account");
    let barge = barge::Barge::open_with(
        account.clone(),
        barge::os::platform(),
        Arc::new(barge::SystemClock::new()),
    )
    .unwrap();
    let registry = Registry::open(&account).unwrap();
    registry
        .add(
            Machine::new_without_mac("pc", "127.0.0.1")
                .unwrap()
                .with_daemon_port(port)
                .unwrap(),
        )
        .unwrap();
    registry.pair_client("pc", "fixture", &[7; 32]).unwrap();
    if pinned {
        let mut state = crate::State::new(PowerState::Awake, 42).with_machine_id("mid-old");
        state.authenticated_key = Some(auth::key_fingerprint(&[7; 32]));
        state.sealing_public_key = Some("11".repeat(32));
        crate::backfill(&registry, "pc", &state).unwrap();
    }
    std::fs::write(
        account.join("secrets.json"),
        r#"{"secrets":{"probe":{"source":{"command":["/bin/echo","named-secret-fixture"]},"machines":["pc"],"phases":["command"],"present":{"env":"PROBE_SECRET"}}}}"#,
    ).unwrap();
    std::fs::write(
        account.join("run-targets.json"),
        r#"{"remote":[{"machine":"pc","platform":"linux-x86_64","max":1}]}"#,
    )
    .unwrap();
    let bundle = tmp.path().join("unused.bundle");
    std::fs::write(&bundle, b"fixture bundle").unwrap();
    let request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        version: RunVersion::V2,
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: "https://github.com/org/repo.git".to_owned(),
            base: BASE.to_owned(),
            tree: BASE.to_owned(),
            bundle: Some(bundle),
            archive: None,
            patch: None,
        },
        command: vec!["test".to_owned()],
        cwd: None,
        env: Default::default(),
        env_place_defaults: Default::default(),
        budget: Duration::from_secs(10),
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner: RunOwner::Checkout(tmp.path().to_owned()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: vec!["probe".to_owned()],
        submodules: Some(SubmoduleMode::Checkout),
    };
    let Resolution::Remote { lease, .. } = barge.run_resolve(&request, None, &mut |_| {}).unwrap()
    else {
        panic!("expected remote lease");
    };
    let result = run_remote(&lease, &request, &mut |_| {}).unwrap();
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();

    assert!(
        matches!(
            result.outcome,
            RunOutcome::Infrastructure {
                stage,
                ref reason,
            } if stage == expected_stage && reason.contains(expected_reason)
        ),
        "expected refusal before syncing, got {result:?}"
    );
    let seen = paths.lock().unwrap();
    assert!(
        !seen.is_empty() && seen.iter().all(|line| line.starts_with("GET /v1/state?")),
        "{seen:?}"
    );
}

#[test]
fn cold_wake_start_checks_run_capabilities_before_sending_the_request() {
    use crate::protocol::RunStartResponse;
    use crate::{Machine, Registry};
    use barge::run::RunVersion;
    use std::net::TcpListener;

    for (submodules_supported, requested_image, images_supported, advertised_image, refusal) in [
        (false, None, false, None, None),
        (true, None, false, None, None),
        (true, Some("custom"), true, Some("custom"), None),
        (
            true,
            Some("custom"),
            false,
            Some("custom"),
            Some("does not support named run images"),
        ),
        (
            true,
            Some("custom"),
            true,
            Some("other"),
            Some("does not advertise run image profile"),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let wake_marker = tmp.path().join("awake");
        let wake_script = tmp.path().join("wake");
        std::fs::write(
            &wake_script,
            format!("#!/bin/sh\ntouch '{}'\n", wake_marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&wake_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wake_marker_srv = wake_marker.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let start_json = Arc::new(Mutex::new(Option::<String>::None));
        let start_json_srv = Arc::clone(&start_json);
        let synced = Arc::new(AtomicBool::new(false));
        let synced_srv = Arc::clone(&synced);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 2048];
                        let Some(header_end) = (loop {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos);
                            }
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                break None;
                            }
                            raw.extend_from_slice(&buf[..n]);
                        }) else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
                        let content_len = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + 4 + content_len {
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..n]);
                        }
                        let body_str = String::from_utf8_lossy(
                            &raw[header_end + 4..raw.len().min(header_end + 4 + content_len)],
                        )
                        .to_string();
                        let req_line = head.lines().next().unwrap_or("");
                        if req_line.starts_with("GET /v1/state") {
                            let awake = wake_marker_srv.exists();
                            let mut state = serde_json::json!({
                                "schema": "barge.machine-state/2",
                                "power": if awake { "awake" } else { "asleep" },
                                "observed_at_unix_ms": 42,
                                "machine_id": "mid-1",
                                "mode": "managed",
                                "sealing_public_key": "11".repeat(32),
                            });
                            if awake {
                                let mut capabilities = Vec::new();
                                if submodules_supported {
                                    capabilities.push("submodules");
                                }
                                if submodules_supported {
                                    capabilities.push("env_places");
                                }
                                if images_supported {
                                    capabilities.push("images");
                                }
                                if let Some(image) = advertised_image {
                                    state["run_images"] = serde_json::json!([image]);
                                }
                                state["run_capabilities"] = serde_json::json!(capabilities);
                            }
                            let body = state.to_string();
                            let resp = signed_json_response(&head, 200, &body);
                            let _ = stream.write_all(resp.as_bytes());
                        } else if req_line.starts_with("POST /v1/runs/have") {
                            synced_srv.store(true, Ordering::Relaxed);
                            let body = serde_json::to_string(&RunHaveResponse::new(
                                "https://git.internal.example/org/app.git",
                                vec![BASE.to_owned()],
                            ))
                            .unwrap();
                            let resp = signed_json_response(&head, 200, &body);
                            let _ = stream.write_all(resp.as_bytes());
                        } else if req_line.starts_with("POST /v1/runs/start") {
                            *start_json_srv.lock().unwrap() = Some(body_str.clone());
                            let start_req: RunStartRequest =
                                serde_json::from_str(&body_str).unwrap();
                            let body = serde_json::to_string(&RunStartResponse::new(
                                &start_req.request_id,
                            ))
                            .unwrap();
                            let resp = signed_json_response(&head, 202, &body);
                            let _ = stream.write_all(resp.as_bytes());
                        } else if req_line.starts_with("GET /v1/runs/")
                            && req_line.contains("/stream")
                        {
                            let id = req_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("")
                                .trim_start_matches("/v1/runs/")
                                .trim_end_matches("/stream");
                            let res = RunResult {
                                machine: "pc".to_owned(),
                                platform: barge::run::Platform {
                                    os: "linux".to_owned(),
                                    arch: "x86_64".to_owned(),
                                },
                                repo: "https://git.internal.example/org/app.git".to_owned(),
                                base: BASE.to_owned(),
                                tree: BASE.to_owned(),
                                patch_digest: None,
                                toolchain: None,
                                command: vec!["test".to_owned()],
                                cwd: None,
                                started_ms: 1,
                                finished_ms: 2,
                                waking_ms: None,
                                failed_stage: None,
                                outcome: RunOutcome::Exited { code: 0 },
                                log: LogRef {
                                    digest: digest(b""),
                                    location: format!("{LOG_PATH}{id}"),
                                },
                                area: None,
                                outputs: Vec::new(),
                                source_mode: None,
                                image: None,
                                mode: None,
                                labels: Vec::new(),
                            };
                            let ev = RunStreamEvent::new(
                                1,
                                1,
                                RunStreamEventKind::Finished {
                                    result: Box::new(res),
                                },
                            );
                            let mac = fixture_mac(&head);
                            let tag = mac.sign(200, "run-stream", b"").unwrap();
                            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n{}: {tag}\r\nConnection: close\r\n\r\n", auth::RESPONSE_SIGNATURE);
                            let mut body = serde_json::to_string(&ev).unwrap();
                            let tag = mac.sign(200, "run-event", body.as_bytes()).unwrap();
                            body.pop();
                            let _ = writeln!(stream, r#"{body},"response_mac":"{tag}"}}"#);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let account = tmp.path().join("account");
        let barge = barge::Barge::open_with(
            account.clone(),
            barge::os::platform(),
            Arc::new(barge::SystemClock::new()),
        )
        .unwrap();
        let registry = Registry::open(&account).unwrap();
        registry
            .add(
                Machine::new_without_mac("pc", "127.0.0.1")
                    .unwrap()
                    .with_daemon_port(port)
                    .unwrap()
                    .with_wake_command(Some(vec![wake_script.display().to_string()]))
                    .unwrap(),
            )
            .unwrap();
        registry.pair_client("pc", "fixture", &[7; 32]).unwrap();
        std::fs::write(
            account.join("run-targets.json"),
            r#"{"remote":[{"machine":"pc","platform":"linux-x86_64","max":1}]}"#,
        )
        .unwrap();
        let bundle = tmp.path().join("unused.bundle");
        std::fs::write(&bundle, b"fixture bundle").unwrap();
        let request = RunRequest {
            platform: PlatformConstraint::Any,
            needs: Default::default(),
            image: requested_image.map(str::to_owned),
            version: RunVersion::V2,
            prepare: Some(vec!["true".to_owned()]),
            command_offline: false,
            source: RunSource {
                repo: "https://git.internal.example/org/app.git".to_owned(),
                base: BASE.to_owned(),
                tree: BASE.to_owned(),
                bundle: Some(bundle),
                archive: None,
                patch: None,
            },
            command: vec!["test".to_owned()],
            cwd: None,
            env: BTreeMap::from([("CARGO_HOME".to_owned(), "/explicit/cargo".to_owned())]),
            env_place_defaults: BTreeMap::from([
                (
                    "CARGO_HOME".to_owned(),
                    "$BARGE_SHARED_CACHE_DIR/cargo".to_owned(),
                ),
                (
                    "BUN_INSTALL_CACHE_DIR".to_owned(),
                    "$BARGE_SHARED_CACHE_DIR/bun".to_owned(),
                ),
            ]),
            budget: Duration::from_secs(10),
            fallback: Fallback::RemoteOnly,
            container_project: None,
            owner: RunOwner::Checkout(tmp.path().to_owned()),
            outputs: Vec::new(),
            outputs_max_bytes: None,
            secrets: Vec::new(),
            submodules: None,
        };
        let Resolution::Remote { lease, .. } =
            run_resolve(&barge, &request, None, &mut |_| {}).unwrap()
        else {
            panic!("expected remote lease");
        };
        let result = run_remote(&lease, &request, &mut |_| {}).unwrap();
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();

        assert!(
            wake_marker.exists(),
            "the initially asleep daemon was woken"
        );
        if let Some(refusal) = refusal {
            assert!(
                matches!(
                    result.outcome,
                    RunOutcome::Infrastructure { stage: RunStage::Syncing, ref reason }
                        if reason.contains(refusal) && reason.contains("custom")
                ),
                "{result:?}"
            );
            assert!(!synced.load(Ordering::Relaxed));
            assert!(start_json.lock().unwrap().is_none());
            continue;
        }
        assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");
        let raw_start = start_json.lock().unwrap().clone().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw_start).unwrap();
        assert_eq!(
            parsed.get("image").and_then(serde_json::Value::as_str),
            requested_image
        );
        if requested_image.is_none() {
            assert!(parsed.get("image").is_none(), "{raw_start}");
        }
        assert_eq!(parsed["env"]["CARGO_HOME"], "/explicit/cargo");
        assert_eq!(
            parsed["env"].get("BUN_INSTALL_CACHE_DIR").is_some(),
            submodules_supported,
            "{raw_start}"
        );
        assert!(parsed.get("env_place_defaults").is_none(), "{raw_start}");
        assert_eq!(
            parsed.get("git_relay_hosts").is_some(),
            submodules_supported,
            "{raw_start}"
        );
        if submodules_supported {
            let hosts = parsed["git_relay_hosts"].as_array().unwrap();
            assert!(hosts.iter().any(|h| h == "github.com"), "{hosts:?}");
            assert!(
                hosts.iter().any(|h| h == "git.internal.example"),
                "{hosts:?}"
            );
        }
    }
}

#[test]
fn remote_run_rejects_worktree_owner_before_source_or_contact() {
    use crate::{Machine, Registry};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let contacted = Arc::new(AtomicBool::new(false));
    let contacted_srv = Arc::clone(&contacted);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok(_) => {
                    contacted_srv.store(true, Ordering::Relaxed);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let account = tmp.path().join("account");
    let barge = barge::Barge::open_with(
        account.clone(),
        barge::os::platform(),
        Arc::new(barge::SystemClock::new()),
    )
    .unwrap();
    Registry::open(&account)
        .unwrap()
        .add(
            Machine::new_without_mac("pc", "127.0.0.1")
                .unwrap()
                .with_daemon_port(port)
                .unwrap(),
        )
        .unwrap();
    std::fs::write(
        account.join("run-targets.json"),
        r#"{"remote":[{"machine":"pc","platform":"linux-x86_64","max":1}]}"#,
    )
    .unwrap();

    let bundle = tmp.path().join("supplied.bundle");
    std::fs::write(&bundle, b"fixture bundle").unwrap();
    let archive = tmp.path().join("supplied.tar.gz");
    std::fs::write(&archive, b"fixture archive").unwrap();

    let mut base_request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        version: Default::default(),
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: REPO.to_owned(),
            base: BASE.to_owned(),
            tree: BASE.to_owned(),
            bundle: Some(bundle.clone()),
            archive: None,
            patch: None,
        },
        command: vec!["test".to_owned()],
        cwd: None,
        env: Default::default(),
        env_place_defaults: Default::default(),
        budget: Duration::from_secs(10),
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner: RunOwner::Checkout(tmp.path().to_owned()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        submodules: None,
    };
    let Resolution::Remote { lease, .. } =
        barge.run_resolve(&base_request, None, &mut |_| {}).unwrap()
    else {
        panic!("expected remote lease");
    };

    base_request.owner = RunOwner::Worktree("wt-legacy-1".to_owned());

    let cases = [
        ("bundle", Some(bundle), None),
        ("archive", None, Some(archive)),
        ("generated", None, None),
    ];
    for (label, bundle, archive) in cases {
        let mut req = base_request.clone();
        req.source.bundle = bundle;
        req.source.archive = archive;

        let err = run_remote(&lease, &req, &mut |_| {}).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Usage, "{label}: {err}");
        assert!(
            err.message().contains("worktree pools have been removed"),
            "{label}: {err}"
        );

        let client = Fake::default();
        let sync_res = execute(
            &client,
            &lease,
            &req,
            initial_result(&lease, &req, None),
            None,
            &mut |_| {},
            None,
        )
        .unwrap();
        assert!(
            matches!(
                sync_res.outcome,
                RunOutcome::Infrastructure {
                    stage: RunStage::Syncing,
                    ref reason,
                } if reason.contains("worktree pools have been removed")
            ),
            "{label}: {sync_res:?}"
        );
        assert_eq!(client.have_calls.load(Ordering::Relaxed), 0, "{label}");
        assert_eq!(client.upload_calls.load(Ordering::Relaxed), 0, "{label}");
        assert!(client.started.lock().unwrap().is_none(), "{label}");
    }

    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert!(!contacted.load(Ordering::Relaxed));
}

#[test]
fn the_relay_learns_submodule_urls_from_the_run_tree_and_nested_checkouts() {
    let checkout = tempfile::tempdir().unwrap();
    let nested = checkout.path().join("vendor/dep");
    std::fs::create_dir_all(&nested).unwrap();
    let commit = |dir: &Path, modules: &str| {
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "user.name", "Barge"]);
        git(dir, &["config", "user.email", "barge@example.test"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join(".gitmodules"), modules).unwrap();
        git(dir, &["add", ".gitmodules"]);
        git(dir, &["commit", "--quiet", "-m", "modules"]);
        git(dir, &["rev-parse", "HEAD"])
    };
    let nested_head = commit(
        &nested,
        "[submodule \"leaf\"]\n\tpath = leaf\n\turl = ../leaf.git\n",
    );
    commit(
        checkout.path(),
        concat!(
            "[submodule \"dep\"]\n\tpath = vendor/dep\n\turl = ../dep.git\n",
            "[submodule \"other\"]\n\tpath = other\n",
            "\turl = https://git.internal.example/org/other.git\n",
        ),
    );
    let gitlink = format!("160000,{nested_head},vendor/dep");
    git(
        checkout.path(),
        &["update-index", "--add", "--cacheinfo", &gitlink],
    );
    git(checkout.path(), &["commit", "--quiet", "-m", "gitlink"]);
    let head = git(checkout.path(), &["rev-parse", "HEAD"]);
    let source = RunSource {
        repo: "https://git.internal.example/org/app.git".into(),
        base: head.clone(),
        tree: git(checkout.path(), &["rev-parse", "HEAD^{tree}"]),
        bundle: None,
        archive: None,
        patch: None,
    };
    let mut urls = super::source::submodule_urls(checkout.path(), &source);
    urls.sort();
    assert_eq!(
        urls,
        [
            "https://git.internal.example/org/dep.git",
            "https://git.internal.example/org/leaf.git",
            "https://git.internal.example/org/other.git",
        ]
    );
}

#[test]
fn native_refusal_from_state_only_applies_to_native_machines() {
    use crate::NativeIsolationState;

    let refused = NativeIsolationState {
        ready: false,
        reason: Some("Landlock ABI 6 is below 9".to_string()),
    };
    let ready = NativeIsolationState {
        ready: true,
        reason: None,
    };

    assert_eq!(
        native_refusal_from_state(false, Some(&refused)),
        Some("Landlock ABI 6 is below 9".to_string())
    );
    assert_eq!(
        native_refusal_from_state(true, Some(&refused)),
        None,
        "a machine with a default runs.image runs in containers, not natively"
    );
    assert_eq!(native_refusal_from_state(false, Some(&ready)), None);
    assert_eq!(native_refusal_from_state(false, None), None);
}

#[test]
fn prepare_start_refuses_native_run_before_sync_when_daemon_refuses_native() {
    let mut state = crate::State::new(PowerState::Awake, 1);
    state.native_isolation = Some(crate::NativeIsolationState {
        ready: false,
        reason: Some("Landlock ABI 6 is below 9".to_string()),
    });
    let identity = RemoteIdentity::from_state(state).unwrap();
    assert_eq!(
        identity.native_refusal.as_deref(),
        Some("Landlock ABI 6 is below 9")
    );

    let (_tmp, lease, request) = fixture();
    let client = Fake::default();
    let mut progress = SourceProgress::default();
    let mut events = |_event: RunEvent| {};
    let err = prepare_start(
        &client,
        SyncTarget {
            machine: lease.machine(),
            slot: Some(lease.slot()),
        },
        &request,
        &mut progress,
        None,
        &identity,
        Vec::new(),
        None,
        &mut events,
        None,
    )
    .err()
    .expect("native run must be refused before syncing source");
    assert_eq!(err.error.kind(), ErrorKind::Refused);
    assert!(
        err.error.message().contains("Landlock ABI 6 is below 9"),
        "{}",
        err.error
    );
    assert_eq!(client.have_calls.load(Ordering::Relaxed), 0);
    assert_eq!(client.upload_calls.load(Ordering::Relaxed), 0);
    assert!(client.started.lock().unwrap().is_none());

    // Once the daemon recovers and reports native_isolation.ready = true,
    // prepare_start admits the native run and proceeds to sync.
    let mut recovered_state = crate::State::new(PowerState::Awake, 2);
    recovered_state.native_isolation = Some(crate::NativeIsolationState {
        ready: true,
        reason: None,
    });
    let recovered = RemoteIdentity::from_state(recovered_state).unwrap();
    assert!(recovered.native_refusal.is_none());
    let prepared = prepare_start(
        &client,
        SyncTarget {
            machine: lease.machine(),
            slot: Some(lease.slot()),
        },
        &request,
        &mut progress,
        None,
        &recovered,
        Vec::new(),
        None,
        &mut events,
        None,
    )
    .expect("recovered daemon must admit native run");
    assert!(prepared.is_some());
    assert_eq!(client.have_calls.load(Ordering::Relaxed), 1);
}
