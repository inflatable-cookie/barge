//! End-to-end tests for `barged`'s remote-run endpoints and executor against a
//! local git repository fixture (no network, loopback only).

// An integration test target is its own crate, and its fixture helpers are not
// inside a `#[test]` function, where `clippy.toml` grants the exception. Tests
// may unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{
    Fallback, OutputRecord, OutputSpec, OutputStatus, PlatformConstraint, Resolution, RunMode,
    RunOutcome, RunOwner, RunPhase, RunRequest, RunResult, RunSource, RunSourceMode, RunStage,
    RunVersion, SubmoduleMode,
};
use barge::testing::TempDir;
use barge::{Barge, FakeOs, ManualClock as BargeClock, VolumeRegistration};
use barge_machine::daemon::with_loopback_completion;
use barge_machine::{
    auth, base64, run_remote, seal_json, source_upload, DaemonError, Machine, PowerActionKind,
    PowerRequest, Registry, ResolvedSecret, RunCancelRequest, RunCancelResponse, RunEvent,
    RunFinishResponse, RunHaveRequest, RunHaveResponse, RunLogResponse, RunSourceEncoding,
    RunSourceUpload, RunStartRequest, RunStartResponse, RunStreamEvent, RunStreamEventKind,
    RunUploadRequest, RunUploadResponse, SealContext, SecretPresentation, RUN_OUTPUT_SHA256_HEADER,
    SEAL_PURPOSE_RUN_SECRETS,
};
use barged::config::{RunIsolation, DEFAULT_RUN_MAX_SEED_BYTES};
use barged::runs::git_credentials::AuditLogger;
use barged::runs::RunWait;
use barged::{
    Clock, Config, Daemon, Error, HostEnv, IdleInhibitor, PeerError, PeerLookup, PeerNode,
    PowerBackend, PowerController, PowerTransition, RunManager, RunsConfig, TransitionEnd,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

#[path = "runs/tunnels.rs"]
mod tunnels;

#[derive(Debug)]
struct FixedPeer(Option<PeerNode>);

impl PeerLookup for FixedPeer {
    fn identify(&self, _peer: SocketAddr) -> std::result::Result<PeerNode, PeerError> {
        self.0
            .clone()
            .ok_or_else(|| PeerError::new("unidentified peer"))
    }
}

#[derive(Debug)]
struct NoPower;

impl PowerBackend for NoPower {
    fn perform(
        &self,
        _action: barge_machine::PowerActionKind,
    ) -> barged::Result<Box<dyn PowerTransition>> {
        Err(Error::new("no power in run tests"))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> barged::Result<IdleInhibitor> {
        Err(Error::new("no sleep lock in run tests"))
    }
}

/// A power backend that counts the idle-sleep locks held at once, and can be
/// told to refuse them. Each lock's drop is the release, as a logind
/// descriptor close is.
#[derive(Debug)]
struct SleepLocks {
    held: Arc<AtomicUsize>,
    refuse: bool,
}

impl PowerBackend for SleepLocks {
    fn perform(
        &self,
        _action: barge_machine::PowerActionKind,
    ) -> barged::Result<Box<dyn PowerTransition>> {
        Err(Error::new("no power in run tests"))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> barged::Result<IdleInhibitor> {
        if self.refuse {
            return Err(Error::new("logind refused the sleep lock"));
        }
        self.held.fetch_add(1, Ordering::SeqCst);
        Ok(IdleInhibitor::new(HeldLock(Arc::clone(&self.held))))
    }
}

#[derive(Debug)]
struct HeldLock(Arc<AtomicUsize>);

impl Drop for HeldLock {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct AtomicClock {
    unix_ms: AtomicU64,
    base: Instant,
    run_ms: AtomicU64,
    wait: Mutex<Option<(RunWait, mpsc::Sender<thread::ThreadId>)>>,
}

impl AtomicClock {
    fn new(now_ms: u64) -> Self {
        Self {
            unix_ms: AtomicU64::new(now_ms),
            base: Instant::now(),
            run_ms: AtomicU64::new(0),
            wait: Mutex::new(None),
        }
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.unix_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    fn advance_run_ms(&self, delta_ms: u64) {
        self.run_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    /// Observe a budgeted wait after the daemon has reached the real dependency.
    fn watch_wait(&self, wait: RunWait) -> mpsc::Receiver<thread::ThreadId> {
        let (send, recv) = mpsc::channel();
        *self.wait.lock().unwrap() = Some((wait, send));
        recv
    }
}

impl Clock for AtomicClock {
    fn now_unix_ms(&self) -> u64 {
        self.unix_ms.load(Ordering::SeqCst)
    }

    fn now_monotonic(&self) -> Instant {
        self.base + Duration::from_millis(self.run_ms.load(Ordering::SeqCst))
    }

    fn uses_realtime_run_watchdog(&self) -> bool {
        false
    }

    fn wait_for_run(&self, wait: RunWait, delay: Duration) {
        if let Some((watch, send)) = self.wait.lock().unwrap().as_ref() {
            if *watch == wait {
                let _ = send.send(thread::current().id());
            }
        }
        thread::sleep(delay);
    }
}

const TEST_RUN_CLIENT_KEY: [u8; 32] = [0x39; 32];

struct TestServer {
    _temp: TempDir,
    volume_mount: PathBuf,
    clock: Arc<AtomicClock>,
    addr: SocketAddr,
    running: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    /// The daemon's power controller, so a test can fire a countdown itself.
    controller: PowerController,
    machine_id: String,
    sealing_public_key: [u8; 32],
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl TestServer {
    fn start(runs_enabled: bool, log_retention_s: u64, host_env: Option<HostEnv>) -> Self {
        Self::start_with_power(runs_enabled, log_retention_s, host_env, Arc::new(NoPower))
    }

    fn start_with_power(
        runs_enabled: bool,
        log_retention_s: u64,
        host_env: Option<HostEnv>,
        power: Arc<dyn PowerBackend>,
    ) -> Self {
        Self::start_configured(
            runs_enabled,
            log_retention_s,
            host_env,
            power,
            1 << 30,
            DEFAULT_RUN_MAX_SEED_BYTES,
        )
    }

    fn start_configured(
        runs_enabled: bool,
        log_retention_s: u64,
        host_env: Option<HostEnv>,
        power: Arc<dyn PowerBackend>,
        outputs_max_bytes: u64,
        max_seed_bytes: u64,
    ) -> Self {
        Self::start_with_image(
            runs_enabled,
            log_retention_s,
            host_env,
            power,
            outputs_max_bytes,
            max_seed_bytes,
            None,
        )
    }

    fn start_with_image(
        runs_enabled: bool,
        log_retention_s: u64,
        host_env: Option<HostEnv>,
        power: Arc<dyn PowerBackend>,
        outputs_max_bytes: u64,
        max_seed_bytes: u64,
        image: Option<String>,
    ) -> Self {
        Self::start_with_run_config(
            RunsConfig {
                enabled: runs_enabled,
                mode: runs_enabled.then_some(RunMode::Managed),
                volume: runs_enabled.then(|| "Builds".to_string()),
                log_retention_s,
                outputs_max_bytes,
                max_seed_bytes,
                image,
                ..RunsConfig::default()
            },
            host_env,
            power,
            None,
        )
    }

    fn start_with_run_config(
        runs_cfg: RunsConfig,
        host_env: Option<HostEnv>,
        power: Arc<dyn PowerBackend>,
        audit_log: Option<AuditLogger>,
    ) -> Self {
        Self::start_with_auth(runs_cfg, host_env, power, audit_log, None)
    }

    fn start_with_auth(
        mut runs_cfg: RunsConfig,
        host_env: Option<HostEnv>,
        power: Arc<dyn PowerBackend>,
        audit_log: Option<AuditLogger>,
        lan_key: Option<&[u8]>,
    ) -> Self {
        // These integration tests exercise run behavior without a real user
        // manager. Opt out explicitly so the default Linux unit isolation is
        // covered by the config tests rather than this shared fixture.
        runs_cfg.isolation = RunIsolation::None;
        let temp = TempDir::new("barged-runs").unwrap();
        let state_dir = temp.child("barged-state");
        let barge_state = temp.child("barge-state");
        let volume_mount = temp.child("volume");
        fs::create_dir_all(&volume_mount).unwrap();

        let fake_os = Arc::new(FakeOs::with_volume(
            &volume_mount,
            "11111111-2222-3333-4444-555555555555",
            50 << 30,
        ));
        let barge_clock = Arc::new(BargeClock::new(1_700_000_000_000));
        let barge = Barge::open_with(&barge_state, fake_os, barge_clock).unwrap();
        barge
            .register_volume(
                VolumeRegistration::new("Builds", &volume_mount)
                    .reserve_bytes(1 << 30)
                    .floor_bytes(64 << 20),
            )
            .unwrap();

        runs_cfg.barge_state_dir = Some(barge_state);
        let mut config_json = serde_json::json!({
            "listen": "127.0.0.1:0",
            "allowed_nodes": ["mac.tailnet.ts.net"],
            "state_dir": state_dir,
            "runs": runs_cfg,
        });
        let path = temp.child("lan.key");
        let key = lan_key.unwrap_or(&TEST_RUN_CLIENT_KEY);
        auth::write_key(&path, &auth::hex(key)).unwrap();
        config_json["key_file"] = serde_json::json!(path);
        if lan_key.is_some() {
            config_json["mode"] = serde_json::json!("lan");
        }
        let config = Config::parse(&serde_json::to_vec(&config_json).unwrap()).unwrap();
        let clock = Arc::new(AtomicClock::new(1_700_000_000_000));
        let controller = PowerController::new(power, clock.clone());
        let auth_clock = Arc::new(barged::SystemClock);
        let daemon = Daemon::new(
            &config,
            controller.clone(),
            Arc::new(FixedPeer(Some(PeerNode::new("n1", "mac.tailnet.ts.net")))),
            auth_clock,
        )
        .unwrap();
        let machine_id = daemon.state_store().machine_id().to_string();
        let sealing_public_key = daemon.state_store().sealing_key().public_key_bytes();
        let mut run_manager = RunManager::new(&config.runs, "test-pc".to_string(), clock.clone())
            .with_barge(barge)
            .with_power(controller.clone())
            .with_exec_helper(PathBuf::from(env!("CARGO_BIN_EXE_barged")))
            .with_state_dir(config.resolved_state_dir())
            .with_sealing_key(
                machine_id.clone(),
                Arc::clone(daemon.state_store().sealing_key()),
            );
        if let Some(env) = host_env {
            run_manager = run_manager.with_host_env(env);
        }
        if let Some(logger) = audit_log {
            run_manager = run_manager.with_audit_log(logger);
        }
        let daemon = daemon.with_runs(Arc::new(run_manager));
        daemon.validate_startup().unwrap();

        let listener = daemon.bind().unwrap();
        let addr = listener.local_addr().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let handle = thread::spawn(move || {
            daemon.serve(listener, &flag).unwrap();
        });

        Self {
            _temp: temp,
            volume_mount,
            clock,
            addr,
            running,
            handle: Some(handle),
            controller,
            machine_id,
            sealing_public_key,
        }
    }

    fn request(&self, method: &str, path: &str, body: Option<&[u8]>) -> (u16, String) {
        request_at(self.addr, method, path, body.unwrap_or(&[]), &[])
    }

    fn upload_source(
        &self,
        metadata: &RunSourceUpload,
        source: &[u8],
        patch: &[u8],
    ) -> (u16, String) {
        let body = binary_body(metadata, source, patch);
        let digest = auth::hex(&Sha256::digest(&body));
        request_at(
            self.addr,
            "POST",
            source_upload::PATH,
            &body,
            &[(source_upload::SHA256_HEADER, &digest)],
        )
    }

    fn post_json<Req: serde::Serialize>(&self, path: &str, doc: &Req) -> (u16, String) {
        let bytes = serde_json::to_vec(doc).unwrap();
        self.request("POST", path, Some(&bytes))
    }

    /// A GET whose body is raw bytes, with its headers in lower case.
    fn get_raw(&self, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut stream = TcpStream::connect(self.addr).unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8_lossy(&response[..split]).into_owned();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let headers = head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        (status, headers, response[split + 4..].to_vec())
    }

    fn stream_events(&self, path: &str) -> (u16, Vec<RunStreamEvent>) {
        self.stream_events_after_attach(path, || {})
    }

    fn stream_events_after_attach(
        &self,
        path: &str,
        attached: impl FnOnce(),
    ) -> (u16, Vec<RunStreamEvent>) {
        let (status, mut reader) = open_run_stream(self.addr, path);
        if status != 200 {
            return (status, Vec::new());
        }
        attached();
        // On the wire, keepalives reuse the Syncing stage. Keep its first
        // occurrence and ignore later ones when asserting run stages and output.
        let mut saw_syncing = false;
        let events = std::iter::from_fn(|| read_stream_event(&mut reader))
            .filter(|event| {
                if matches!(
                    event.event,
                    RunStreamEventKind::Stage {
                        stage: RunStage::Syncing
                    }
                ) {
                    return !std::mem::replace(&mut saw_syncing, true);
                }
                true
            })
            .collect();
        (status, events)
    }

    fn wait_for_result(&self, request_id: &str) -> RunResult {
        let path = format!("/v1/runs/{request_id}/result");
        let (status, body) = self.request("GET", &path, None);
        let body = if status == 200 {
            body
        } else {
            assert_eq!(status, 409, "unexpected status {status}: {body}");
            wait_for_stream_event(self.addr, request_id, |kind| {
                matches!(kind, RunStreamEventKind::Finished { .. })
            });
            let (status, body) = self.request("GET", &path, None);
            assert_eq!(status, 200, "{body}");
            body
        };
        let parsed: RunFinishResponse = serde_json::from_str(&body).unwrap();
        parsed.result
    }

    fn expire_run(&self, request_id: &str, budget_ms: u64) -> RunResult {
        self.clock.advance_run_ms(budget_ms);
        self.wait_for_result(request_id)
    }
}

#[test]
fn service_survives_disconnect_renews_and_stops_when_its_lease_lapses() {
    use barge_machine::{DaemonClient, ServicePhase, ServicePort, ServiceStart};

    let held = Arc::new(AtomicUsize::new(0));
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_owned()),
            max_services: 1,
            max_service_ttl_s: 5,
            ..RunsConfig::default()
        },
        None,
        Arc::new(SleepLocks {
            held: Arc::clone(&held),
            refuse: false,
        }),
        None,
    );
    let fixture = GitFixture::new(&[("a.txt", "service fixture")]);
    let repo = "https://example.invalid/service.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-service",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None
                ),
            )
            .0,
        200
    );

    let client = DaemonClient::at(format!("http://{}", server.addr));
    with_loopback_completion(server.addr, || {
        let mut run = sleep_run("service-test", repo, &fixture, 0, 0);
        run.version = RunVersion::V2;
        run.env
            .insert("RUN_SERVICE_TEST_FIXTURE".to_owned(), "1".to_owned());
        run.command = vec![
            std::env::current_exe()
                .unwrap()
                .into_os_string()
                .into_string()
                .unwrap(),
            "--exact".to_owned(),
            "service_listener_fixture".to_owned(),
            "--nocapture".to_owned(),
        ];
        let request = ServiceStart::new(
            run.clone(),
            Some(1),
            vec![ServicePort {
                name: "http".to_owned(),
                port: 4173,
            }],
        );
        let receipt = client.service_start(&request).unwrap();
        assert_eq!(receipt.id, "service-test");
        let mut control = wait_for_stream_event(server.addr, "service-test", |event| {
            matches!(
                event,
                RunStreamEventKind::Stage {
                    stage: RunStage::Running
                }
            )
        });

        // Read through EOF to observe the daemon processing the disconnect.
        control
            .get_ref()
            .shutdown(std::net::Shutdown::Write)
            .unwrap();
        control.read_to_end(&mut Vec::new()).unwrap();
        let status = client.service_status("service-test").unwrap();
        assert_eq!(status.phase, ServicePhase::Running);
        assert_eq!(held.load(Ordering::SeqCst), 1);
        let address = status.ports[0].address.unwrap();
        assert!(address.ip().is_loopback());
        let mut follow = BufReader::new(client.service_follow_logs("service-test").unwrap());
        let mut line = String::new();
        let ready = loop {
            line.clear();
            assert_ne!(follow.read_line(&mut line).unwrap(), 0);
            if let Some((_, ready)) = line.split_once("listening ") {
                break ready;
            }
        };
        let parts: Vec<_> = ready.split_whitespace().collect();
        let port = address.port().to_string();
        assert_eq!(parts[1..], [port.as_str(), port.as_str()]);
        let pid = parts[0];
        let mut reply = [0; 5];
        TcpStream::connect(address)
            .unwrap()
            .read_exact(&mut reply)
            .unwrap();
        assert_eq!(&reply, b"ready");
        assert!(Command::new("/bin/kill")
            .args(["-0", pid])
            .status()
            .unwrap()
            .success());

        assert_eq!(client.service_list().unwrap().services, vec![status]);
        let ordinary = client.state().unwrap();
        assert_eq!(ordinary.max_services, None);
        assert!(ordinary.services.is_empty());
        let opted_in = client.state_with_runs().unwrap();
        assert_eq!(opted_in.max_services, Some(1));
        assert_eq!(opted_in.services.len(), 1);
        assert_eq!(opted_in.active_runs, Some(1));

        // A service cannot win a second service slot, but a batch for the
        // very same repo and slot can start while it is running.
        run.request_id = "other-service".to_owned();
        let error = client
            .service_start(&ServiceStart::new(run, None, Vec::new()))
            .unwrap_err();
        assert!(error.message().contains("service slot"), "{error}");
        let mut batch = sleep_run("batch-with-service", repo, &fixture, 0, 30_000);
        batch.version = RunVersion::V2;
        batch.command = ["/bin/sh", "-c", "exit 0"].map(str::to_owned).to_vec();
        assert_eq!(server.post_json("/v1/runs/start", &batch).0, 202);
        assert_eq!(
            server.wait_for_result("batch-with-service").outcome,
            RunOutcome::Exited { code: 0 }
        );
        assert!(client
            .state_with_runs_and_power()
            .unwrap()
            .keep_awake_until_unix_ms
            .is_none());
        assert_eq!(held.load(Ordering::SeqCst), 1);

        server.clock.advance_ms(900);
        server.clock.advance_run_ms(900);
        let renewed = client.service_renew("service-test", Some(2)).unwrap();
        assert_eq!(
            renewed.lease_until_unix_ms,
            server.clock.now_unix_ms() + 2_000
        );
        server.clock.advance_ms(100);
        server.clock.advance_run_ms(100);
        assert_eq!(
            client.service_status("service-test").unwrap().phase,
            ServicePhase::Running
        );
        // The same upgrade is available to an allowlisted tailnet caller,
        // without a paired LAN signature.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut tunnel = runtime.block_on(async {
            use tokio::io::AsyncReadExt;
            let mut tunnel = client
                .service_connect("service-test", "http")
                .await
                .unwrap();
            let mut ready = [0; 5];
            tunnel.read_exact(&mut ready).await.unwrap();
            assert_eq!(&ready, b"ready");
            tunnel
        });
        server.clock.advance_ms(1_900);
        server.clock.advance_run_ms(1_900);
        assert_eq!(
            server.wait_for_result("service-test").outcome,
            RunOutcome::Cancelled
        );
        follow.read_to_end(&mut Vec::new()).unwrap();
        runtime.block_on(async {
            use tokio::io::AsyncReadExt;
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(5), tunnel.read(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        });
        let ended = client.service_status("service-test").unwrap();
        assert_eq!(ended.phase, ServicePhase::Finished);
        assert!(ended.lease_expired);
        assert!(!Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success());
        assert!(TcpStream::connect(address).is_err());
        let tail = client.service_logs("service-test").unwrap();
        assert!(
            String::from_utf8(base64::decode(&tail.content_base64).unwrap())
                .unwrap()
                .contains(&line)
        );
        assert!(client.service_list().unwrap().services.is_empty());
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(
            client
                .state_with_runs_and_power()
                .unwrap()
                .keep_awake_until_unix_ms,
            Some(server.clock.now_unix_ms() + 600_000)
        );
        assert!(client.service_renew("service-test", Some(1)).is_err());
    });
}

#[test]
fn foreign_listener_during_service_handoff_is_never_published() {
    use barge_machine::{DaemonClient, ServicePhase, ServicePort, ServiceStart};
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_owned()),
            max_services: 1,
            ..RunsConfig::default()
        },
        None,
        Arc::new(NoPower),
        None,
    );
    let fixture = GitFixture::new(&[("a.txt", "handoff fixture")]);
    let repo = "https://example.invalid/handoff.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-handoff",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                )
            )
            .0,
        200
    );
    let control = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut run = sleep_run("handoff-service", repo, &fixture, 0, 0);
    run.version = RunVersion::V2;
    run.env
        .insert("RUN_HANDOFF_EXIT_ONE".to_owned(), "1".to_owned());
    run.env.insert(
        "RUN_HANDOFF_CONTROL".to_owned(),
        control.local_addr().unwrap().to_string(),
    );
    run.command = vec![
        std::env::current_exe()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        "--exact".to_owned(),
        "service_handoff_fixture".to_owned(),
        "--nocapture".to_owned(),
    ];
    let client = DaemonClient::at(format!("http://{}", server.addr));
    client
        .service_start(&ServiceStart::new(
            run,
            None,
            vec![ServicePort {
                name: "http".to_owned(),
                port: 4173,
            }],
        ))
        .unwrap();
    let (mut channel, _) = control.accept().unwrap();
    channel
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = [0; 2];
    channel.read_exact(&mut bytes).unwrap();
    let port = u16::from_be_bytes(bytes);
    // The workload has not bound the released reservation. This separate
    // process takes it before allowing the workload to exit.
    let _foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    let starting = client.service_status("handoff-service").unwrap();
    assert_eq!(starting.phase, ServicePhase::Starting);
    assert_eq!(starting.ports[0].address, None);
    channel.write_all(&[1]).unwrap();
    let result = server.wait_for_result("handoff-service");
    assert!(
        matches!(result.outcome, RunOutcome::Infrastructure { ref reason, .. } if reason.contains("exit status: 1") && reason.contains("before owning listener") && reason.contains(&port.to_string()))
    );
    let status = client.service_status("handoff-service").unwrap();
    assert_eq!(status.ports[0].address, None);
}

#[test]
fn replaced_listener_breaks_tunnel_without_sending_client_data() {
    check_missing_listener(true);
}

#[test]
fn refused_connection_breaks_running_service() {
    check_missing_listener(false);
}

fn check_missing_listener(replace: bool) {
    use barge_machine::{DaemonClient, ServicePhase, ServicePort, ServiceStart};
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_owned()),
            max_services: 1,
            ..RunsConfig::default()
        },
        None,
        Arc::new(NoPower),
        None,
    );
    let fixture = GitFixture::new(&[("a.txt", "replacement fixture")]);
    let repo = "https://example.invalid/replacement.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-replacement",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None
                )
            )
            .0,
        200
    );
    let control = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut run = sleep_run("replacement-service", repo, &fixture, 0, 0);
    run.version = RunVersion::V2;
    run.env.insert(
        "RUN_REPLACEMENT_CONTROL".to_owned(),
        control.local_addr().unwrap().to_string(),
    );
    run.command = vec![
        std::env::current_exe()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned(),
        "--exact".to_owned(),
        "service_replacement_fixture".to_owned(),
        "--nocapture".to_owned(),
    ];
    let client = DaemonClient::at(format!("http://{}", server.addr));
    client
        .service_start(&ServiceStart::new(
            run,
            None,
            vec![ServicePort {
                name: "http".to_owned(),
                port: 4173,
            }],
        ))
        .unwrap();
    let (mut channel, _) = control.accept().unwrap();
    channel
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = [0; 2];
    channel.read_exact(&mut bytes).unwrap();
    let port = u16::from_be_bytes(bytes);
    wait_for_stream_event(server.addr, "replacement-service", |event| {
        matches!(
            event,
            RunStreamEventKind::Stage {
                stage: RunStage::Running
            }
        )
    });
    assert_eq!(
        client.service_status("replacement-service").unwrap().phase,
        ServicePhase::Running
    );
    channel.write_all(&[1]).unwrap();
    channel.read_exact(&mut bytes[..1]).unwrap();
    let foreign = replace.then(|| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let error = runtime
        .block_on(client.service_connect("replacement-service", "http"))
        .unwrap_err();
    assert!(error.message().contains("HTTP 502"), "{error}");
    if let Some(foreign) = foreign {
        let (mut incoming, _) = foreign.accept().unwrap();
        incoming
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(incoming.read(&mut [0; 1]).unwrap(), 0);
    }
    let result = server.wait_for_result("replacement-service");
    assert!(
        matches!(result.outcome, RunOutcome::Infrastructure { ref reason, .. } if reason.contains(if replace { "ownership" } else { "refused" }))
    );
    assert_eq!(
        client.service_status("replacement-service").unwrap().ports[0].address,
        None
    );
}

#[test]
fn service_replacement_fixture() {
    let Ok(control) = std::env::var("RUN_REPLACEMENT_CONTROL") else {
        return;
    };
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    let mut channel = TcpStream::connect(control).unwrap();
    channel.write_all(&port.to_be_bytes()).unwrap();
    let mut byte = [0];
    channel.read_exact(&mut byte).unwrap();
    drop(listener);
    channel.write_all(&[1]).unwrap();
    let _ = channel.read(&mut byte);
}

#[test]
fn service_handoff_fixture() {
    let Ok(control) = std::env::var("RUN_HANDOFF_CONTROL") else {
        return;
    };
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    let mut channel = TcpStream::connect(control).unwrap();
    channel.write_all(&port.to_be_bytes()).unwrap();
    let mut proceed = [0];
    channel.read_exact(&mut proceed).unwrap();
    if std::env::var_os("RUN_HANDOFF_EXIT_ONE").is_some() {
        std::process::exit(1);
    }
}

/// Bind the loopback port the daemon handed a service fixture, retrying a
/// briefly held number.
///
/// The daemon releases its reservation before spawning the service, so the
/// number can still be held by a transient allocator elsewhere on the host
/// (a short-lived socket from another test in the parallel suite) when the
/// fixture binds it. The sleeps below are bounded contention backoff, not
/// synchronisation: the parent still learns readiness from the fixture's log
/// line, and a number held past the deadline panics with the port attached.
fn bind_service_port(port: u16) -> TcpListener {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => return listener,
            Err(error)
                if error.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("service fixture cannot bind port {port}: {error}"),
        }
    }
}

// The integration test relaunches this one test as its host service, using
// a real loopback listener and only the ports supplied by the daemon.
#[test]
fn service_listener_fixture() {
    if std::env::var_os("RUN_SERVICE_TEST_FIXTURE").is_none() {
        return;
    }
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    let named = std::env::var("BARGE_PORT_HTTP").unwrap();
    let listener = bind_service_port(port);
    println!("listening {} {port} {named}", std::process::id());
    for connection in listener.incoming() {
        let mut connection = connection.unwrap();
        connection.write_all(b"ready").unwrap();
        std::io::copy(&mut connection, &mut std::io::sink()).unwrap();
    }
}

#[test]
fn service_routes_are_disabled_with_runs() {
    let server = TestServer::start(false, 604_800, None);
    for (method, path) in [
        ("POST", "/v1/services/start"),
        ("GET", "/v1/services"),
        ("GET", "/v1/services/id"),
        ("POST", "/v1/services/id/renew"),
        ("POST", "/v1/services/id/stop"),
        ("GET", "/v1/services/id/logs"),
        ("GET", "/v1/services/id/logs/follow"),
        ("GET", "/v1/services/id/ports/http/connect"),
    ] {
        let (status, body) = server.request(method, path, None);
        assert_eq!(status, 403, "{path}: {body}");
        assert_eq!(
            serde_json::from_str::<DaemonError>(&body).unwrap().error,
            "runs_disabled"
        );
    }
}

/// A power backend that accepts each action at once, then holds the transition
/// open until the test ends it. The acceptance and the transition are separate,
/// as they are for a delayed logind action.
#[derive(Debug)]
struct GatedPower {
    entered: Mutex<mpsc::Sender<()>>,
    end: Mutex<Option<mpsc::Receiver<TransitionEnd>>>,
}

impl PowerBackend for GatedPower {
    fn perform(
        &self,
        _action: barge_machine::PowerActionKind,
    ) -> barged::Result<Box<dyn PowerTransition>> {
        let end = self
            .end
            .lock()
            .unwrap()
            .take()
            .expect("the test gates one transition");
        Ok(Box::new(GatedTransition {
            entered: self.entered.lock().unwrap().clone(),
            end,
        }))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> barged::Result<IdleInhibitor> {
        Err(Error::new("no sleep lock in run tests"))
    }
}

/// The transition half of [`GatedPower`]. Its wait tells the test it has begun,
/// then blocks until the test sends how it ended.
#[derive(Debug)]
struct GatedTransition {
    entered: mpsc::Sender<()>,
    end: mpsc::Receiver<TransitionEnd>,
}

impl PowerTransition for GatedTransition {
    fn wait(self: Box<Self>, stopping: &AtomicBool) -> TransitionEnd {
        self.entered.send(()).unwrap();
        loop {
            match self.end.recv_timeout(Duration::from_millis(10)) {
                Ok(end) => return end,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if stopping.load(Ordering::SeqCst) {
                        return TransitionEnd::Interrupted;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return TransitionEnd::Failed("the test dropped the gate".to_string());
                }
            }
        }
    }
}

#[test]
fn a_run_is_refused_until_a_power_transition_completes() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let power = Arc::new(GatedPower {
        entered: Mutex::new(entered_tx),
        end: Mutex::new(Some(release_rx)),
    });
    let server = TestServer::start_with_power(true, 604_800, None, power);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/firing.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-firing",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    // A countdown that is already due. It fires on its own thread, as the
    // runner would. The backend accepts it at once, but its transition stays
    // open until the test ends it.
    assert_eq!(
        server
            .post_json("/v1/power", &PowerRequest::new(PowerActionKind::Sleep, 0))
            .0,
        202
    );
    let controller = server.controller.clone();
    let firing = thread::spawn(move || controller.fire_due());
    entered_rx.recv().expect("the power transition begins");

    // The action has been accepted and has not ended. A run admitted now could
    // be suspended under it, so it is refused.
    let (status, body) = server.post_json(
        "/v1/runs/start",
        &sleep_run("firing-run", repo, &fixture, 0, 150),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("power_pending"), "{body}");

    // Once the transition completes, the countdown is spent and runs are admitted again.
    release_tx.send(TransitionEnd::Completed).unwrap();
    assert_eq!(
        firing.join().unwrap(),
        Some(PowerActionKind::Sleep),
        "the countdown fired once"
    );
    let waiting = server.clock.watch_wait(RunWait::Child);
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &sleep_run("firing-run", repo, &fixture, 0, 150),
            )
            .0,
        202
    );
    waiting.recv().unwrap();
    assert_eq!(
        server.expire_run("firing-run", 150).outcome,
        RunOutcome::BudgetExpired
    );
}

/// A child that stays alive until the daemon stops it.
const WAIT_FOR_STOP: &str = "while :; do /bin/sleep 1; done";

/// A run that waits until cancelled or until its budget expires.
fn sleep_run(
    request_id: &str,
    repo: &str,
    fixture: &GitFixture,
    slot: u32,
    budget_ms: u64,
) -> RunStartRequest {
    RunStartRequest::new(
        request_id,
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        shell_argv(WAIT_FOR_STOP),
        BTreeMap::new(),
        budget_ms,
        slot,
        owner(),
    )
}

#[test]
fn the_machine_is_held_awake_exactly_while_a_run_is_active() {
    let held = Arc::new(AtomicUsize::new(0));
    let power = Arc::new(SleepLocks {
        held: Arc::clone(&held),
        refuse: false,
    });
    let server = TestServer::start_with_power(true, 604_800, None, power);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/keep-awake.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-awake",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    // Two overlapping runs, one lock each.
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &sleep_run("awake-a", repo, &fixture, 0, 60_000)
            )
            .0,
        202
    );
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &sleep_run("awake-b", repo, &fixture, 1, 60_000)
            )
            .0,
        202
    );
    let _awake_a = wait_for_stream_event(server.addr, "awake-a", |kind| {
        matches!(
            kind,
            RunStreamEventKind::Stage {
                stage: RunStage::Running
            }
        )
    });
    let _awake_b = wait_for_stream_event(server.addr, "awake-b", |kind| {
        matches!(
            kind,
            RunStreamEventKind::Stage {
                stage: RunStage::Running
            }
        )
    });
    assert_eq!(held.load(Ordering::SeqCst), 2);

    // While runs are active, an explicit power action is refused, not counted down.
    let (status, body) =
        server.post_json("/v1/power", &PowerRequest::new(PowerActionKind::Sleep, 0));
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("run_active"), "{body}");

    // Cancelling one run releases only its own lock.
    assert_eq!(
        server.request("POST", "/v1/runs/awake-a/cancel", None).0,
        200
    );
    assert_eq!(
        server.wait_for_result("awake-a").outcome,
        RunOutcome::Cancelled
    );
    assert_eq!(held.load(Ordering::SeqCst), 1);

    // Only awake-b is still running. Identify its polling thread so we can
    // wait for awake-c to reach its own child before expiring its budget.
    let waiting = server.clock.watch_wait(RunWait::Child);
    let awake_b_thread = waiting.recv().unwrap();
    // A run that expires on its budget releases its lock too.
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &sleep_run("awake-c", repo, &fixture, 0, 150)
            )
            .0,
        202
    );
    while waiting.recv().unwrap() == awake_b_thread {}
    assert_eq!(
        server.expire_run("awake-c", 150).outcome,
        RunOutcome::BudgetExpired
    );
    assert_eq!(held.load(Ordering::SeqCst), 1);

    // The last run to end leaves one lock for the configured linger.
    assert_eq!(
        server.request("POST", "/v1/runs/awake-b/cancel", None).0,
        200
    );
    assert_eq!(
        server.wait_for_result("awake-b").outcome,
        RunOutcome::Cancelled
    );
    assert_eq!(held.load(Ordering::SeqCst), 1);
    let (status, state) = server.request("GET", "/v1/state?power=1", None);
    assert_eq!(status, 200);
    let state: barge_machine::State = serde_json::from_str(&state).unwrap();
    assert_eq!(
        state.keep_awake_until_unix_ms,
        Some(server.clock.now_unix_ms() + 600_000)
    );

    // The explicit sleep route releases the linger before scheduling the action.
    assert_eq!(
        server
            .post_json("/v1/power", &PowerRequest::new(PowerActionKind::Sleep, 0))
            .0,
        202
    );
    assert_eq!(held.load(Ordering::SeqCst), 0);
}

#[test]
fn a_run_goes_ahead_when_the_sleep_lock_is_refused() {
    let held = Arc::new(AtomicUsize::new(0));
    let power = Arc::new(SleepLocks {
        held: Arc::clone(&held),
        refuse: true,
    });
    let server = TestServer::start_with_power(true, 604_800, None, power);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/unlocked.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-unlocked",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );
    let request = RunStartRequest::new(
        "unlocked",
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 0".to_string(),
        ],
        BTreeMap::new(),
        60_000,
        0,
        owner(),
    );
    assert_eq!(server.post_json("/v1/runs/start", &request).0, 202);
    assert_eq!(
        server.wait_for_result("unlocked").outcome,
        RunOutcome::Exited { code: 0 }
    );
    assert_eq!(held.load(Ordering::SeqCst), 0);
}

#[test]
fn a_pending_power_action_refuses_a_run_until_it_is_cancelled() {
    let server = TestServer::start(true, 604_800, None);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/countdown.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-countdown",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    assert_eq!(
        server
            .post_json("/v1/power", &PowerRequest::new(PowerActionKind::Sleep, 60))
            .0,
        202
    );
    let (status, body) = server.post_json(
        "/v1/runs/start",
        &sleep_run("countdown-run", repo, &fixture, 0, 150),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("power_pending"), "{body}");

    assert_eq!(
        server
            .request(
                "POST",
                "/v1/power/cancel",
                Some(br#"{"schema":"barge.power-cancel/1"}"#)
            )
            .0,
        200
    );
    let waiting = server.clock.watch_wait(RunWait::Child);
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &sleep_run("countdown-run", repo, &fixture, 0, 150),
            )
            .0,
        202
    );
    waiting.recv().unwrap();
    assert_eq!(
        server.expire_run("countdown-run", 150).outcome,
        RunOutcome::BudgetExpired
    );
}

fn request_at(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n")
            .into_bytes();
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        write!(request, "Content-Length: {}\r\n", body.len()).unwrap();
    }
    for (name, value) in headers {
        write!(request, "{name}: {value}\r\n").unwrap();
    }
    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(body);
    stream.write_all(&request).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, body.to_owned())
}

fn binary_body(metadata: &RunSourceUpload, source: &[u8], patch: &[u8]) -> Vec<u8> {
    let json = serde_json::to_vec(metadata).unwrap();
    let mut bytes = (json.len() as u32).to_be_bytes().to_vec();
    bytes.extend(json);
    bytes.extend_from_slice(source);
    bytes.extend_from_slice(patch);
    bytes
}

struct GitFixture {
    _temp: TempDir,
    dir: PathBuf,
    head: String,
    tree: String,
    bundle: Vec<u8>,
}

impl GitFixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let temp = TempDir::new("barged-git-fixture").unwrap();
        let dir = temp.child("repo");
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "--quiet"]);
        git(&dir, &["config", "user.name", "Test"]);
        git(&dir, &["config", "user.email", "test@example.invalid"]);
        for (rel, content) in files {
            let path = dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-m", "initial", "--quiet"]);
        let head = git_out(&dir, &["rev-parse", "HEAD"]);
        let tree = git_out(&dir, &["write-tree"]);
        let bundle_path = temp.child("repo.bundle");
        git(
            &dir,
            &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
        );
        let bundle = fs::read(&bundle_path).unwrap();
        Self {
            _temp: temp,
            dir,
            head,
            tree,
            bundle,
        }
    }

    fn make_patch(&self, rel: &str, new_content: &str) -> (Vec<u8>, String) {
        fs::write(self.dir.join(rel), new_content).unwrap();
        let patch = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(["diff", "--binary"])
            .output()
            .unwrap();
        assert!(patch.status.success());
        git(&self.dir, &["add", rel]);
        let dirty_tree = git_out(&self.dir, &["write-tree"]);
        (patch.stdout, dirty_tree)
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn owner() -> RunOwner {
    RunOwner::Worktree("wt-test-1".to_string())
}

#[test]
fn runs_disabled_by_default_refuses_all_run_endpoints() {
    let server = TestServer::start(false, 604_800, None);

    let (status, body) = server.post_json(
        "/v1/runs/have",
        &RunHaveRequest::new("https://example.invalid/r.git", vec!["a".repeat(40)]),
    );
    assert_eq!(status, 403);
    let err: DaemonError = serde_json::from_str(&body).unwrap();
    assert_eq!(err.error, "runs_disabled");

    let (status, _) = server.post_json(
        "/v1/runs/start",
        &RunStartRequest::new(
            "run-disabled",
            "https://example.invalid/r.git",
            "a".repeat(40),
            "b".repeat(40),
            vec!["/bin/echo".to_string(), "hi".to_string()],
            BTreeMap::new(),
            5_000,
            0,
            owner(),
        ),
    );
    assert_eq!(status, 403);

    let (status, _) = server.request("GET", "/v1/runs/logs/run-disabled", None);
    assert_eq!(status, 403);
}

#[test]
fn an_upload_can_be_replayed_with_the_same_request_id_and_content() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let (patch, _) = fixture.make_patch("hello.txt", "after-patch\n");
    let repo = "https://example.invalid/replayed-upload.git";
    let request = RunUploadRequest::new(
        "replayed-upload",
        repo,
        Some(base64::encode(&fixture.bundle)),
        Some(base64::encode(&patch)),
    );

    let (first_status, first_body) = server.post_json("/v1/runs/upload", &request);
    assert_eq!(first_status, 200, "{first_body}");
    let first: RunUploadResponse = serde_json::from_str(&first_body).unwrap();
    assert!(first.bundle_applied);
    assert!(first.patch_digest.is_some());

    let (retry_status, retry_body) = server.post_json("/v1/runs/upload", &request);
    assert_eq!(retry_status, 200, "{retry_body}");
    let retry: RunUploadResponse = serde_json::from_str(&retry_body).unwrap();
    assert_eq!(retry, first);

    let archive = finish_tar(tar_entry("hello.txt", b'0', 0o644, "", b"before\n"));
    let archive_request =
        RunUploadRequest::new("replayed-archive", repo, None, Some(base64::encode(&patch)))
            .with_archive(Some(base64::encode(&archive)));
    let (first_status, first_body) = server.post_json("/v1/runs/upload", &archive_request);
    assert_eq!(first_status, 200, "{first_body}");
    let first: RunUploadResponse = serde_json::from_str(&first_body).unwrap();
    assert!(!first.bundle_applied);
    assert!(first.archive_digest.is_some());
    assert!(first.patch_digest.is_some());

    let (retry_status, retry_body) = server.post_json("/v1/runs/upload", &archive_request);
    assert_eq!(retry_status, 200, "{retry_body}");
    let retry: RunUploadResponse = serde_json::from_str(&retry_body).unwrap();
    assert_eq!(retry, first);
}

#[test]
fn have_upload_patch_apply_stream_log_and_retention() {
    let host_env = HostEnv {
        home: PathBuf::from("/tmp/barge-test-home"),
        path: "/usr/bin:/bin".to_string(),
        user: "barge-test-user".to_string(),
        transient_units: false,
    };
    let server = TestServer::start(true, 60, Some(host_env));
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let (patch, dirty_tree) = fixture.make_patch("hello.txt", "after-patch\n");
    let repo = "https://example.invalid/patch-repo.git";

    // Before upload: mirror does not have the commit.
    let (status, body) = server.post_json(
        "/v1/runs/have",
        &RunHaveRequest::new(repo, vec![fixture.head.clone()]),
    );
    assert_eq!(status, 200, "{body}");
    let have: RunHaveResponse = serde_json::from_str(&body).unwrap();
    assert!(have.have.is_empty());

    // Upload bundle + binary patch.
    let (status, body) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "run-patch-1",
            repo,
            Some(base64::encode(&fixture.bundle)),
            Some(base64::encode(&patch)),
        ),
    );
    assert_eq!(status, 200, "{body}");
    let uploaded: RunUploadResponse = serde_json::from_str(&body).unwrap();
    assert!(uploaded.bundle_applied);
    assert!(uploaded.patch_digest.is_some());

    // After upload: mirror reports the commit.
    let (status, body) = server.post_json(
        "/v1/runs/have",
        &RunHaveRequest::new(repo, vec![fixture.head.clone()]),
    );
    assert_eq!(status, 200);
    let have: RunHaveResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(have.have, vec![fixture.head.clone()]);

    // Start run verifying patched file, allowlisted env, and CARGO_TARGET_DIR placement.
    let mut env = BTreeMap::new();
    env.insert("CUSTOM_ALLOW".to_string(), "allowed-value".to_string());
    let stream_attached = server._temp.child("stream-attached");
    env.insert(
        "STREAM_ATTACHED".to_string(),
        stream_attached.to_str().unwrap().to_string(),
    );
    let (status, body) = server.post_json(
        "/v1/runs/start",
        &RunStartRequest::new(
            "run-patch-1",
            repo,
            fixture.head.clone(),
            dirty_tree.clone(),
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                concat!(
                    "while [ ! -f \"$STREAM_ATTACHED\" ]; do sleep 0.01; done; ",
                    "cat hello.txt; printf 'ALLOW=%s\\nTARGET=%s\\nPATH=%s\\n' ",
                    "\"$CUSTOM_ALLOW\" \"$CARGO_TARGET_DIR\" \"$PATH\"",
                )
                .to_string(),
            ],
            env,
            10_000,
            0,
            owner(),
        ),
    );
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();

    // Let the command finish only once the server has attached a live reader.
    let (status, events) = server.stream_events_after_attach(&started.stream_path, || {
        fs::write(stream_attached, []).unwrap();
    });
    assert_eq!(status, 200);
    let stages: Vec<RunStage> = events
        .iter()
        .filter_map(|e| match &e.event {
            RunStreamEventKind::Stage { stage } => Some(*stage),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        vec![RunStage::Syncing, RunStage::Toolchain, RunStage::Running]
    );
    let finished = events
        .iter()
        .find_map(|e| match &e.event {
            RunStreamEventKind::Finished { result } => Some((**result).clone()),
            _ => None,
        })
        .expect("stream ends with Finished event");
    assert_eq!(finished.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(finished.tree, dirty_tree);
    assert_eq!(finished.patch_digest, uploaded.patch_digest);
    assert!(finished.area.is_some());

    // Fetch retained log and verify digest & output contents.
    let (status, body) = server.request("GET", &finished.log.location, None);
    assert_eq!(status, 200, "{body}");
    let log_doc: RunLogResponse = serde_json::from_str(&body).unwrap();
    let raw_log = base64::decode(&log_doc.content_base64).unwrap();
    let expected_digest = format!("sha256:{}", auth::hex(&Sha256::digest(&raw_log)));
    assert_eq!(log_doc.log.digest, expected_digest);
    assert_eq!(log_doc.log.digest, finished.log.digest);
    let text = String::from_utf8(raw_log).unwrap();
    assert!(text.contains("after-patch"), "{text}");
    assert!(text.contains("ALLOW=allowed-value"), "{text}");
    assert!(
        text.contains(&format!("TARGET={}", server.volume_mount.display())),
        "{text}"
    );
    assert!(
        text.contains("PATH=/tmp/barge-test-home/.cargo/bin:"),
        "{text}"
    );

    // Advance clock past log_retention_s (60s) and verify log is pruned.
    server.clock.advance_ms(61_000);
    let (status, _) = server.request("GET", &finished.log.location, None);
    assert_eq!(status, 404);
}

#[test]
fn tree_mismatch_and_submodules_and_lfs_fail_at_syncing() {
    let server = TestServer::start(true, 604_800, None);

    // 1. Tree mismatch
    let fixture = GitFixture::new(&[("a.txt", "hello\n")]);
    let repo = "https://example.invalid/mismatch.git";
    let (status, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "run-mismatch",
            repo,
            Some(base64::encode(&fixture.bundle)),
            None,
        ),
    );
    assert_eq!(status, 200);
    let (status, _) = server.post_json(
        "/v1/runs/start",
        &RunStartRequest::new(
            "run-mismatch",
            repo,
            fixture.head.clone(),
            "0".repeat(40),
            vec!["/bin/echo".to_string(), "never".to_string()],
            BTreeMap::new(),
            5_000,
            0,
            owner(),
        ),
    );
    assert_eq!(status, 202);
    let result = server.wait_for_result("run-mismatch");
    match result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(stage, RunStage::Syncing);
            assert!(reason.contains("tree mismatch"), "{reason}");
        }
        other => panic!("expected Syncing Infrastructure, got {other:?}"),
    }

    // 2. Submodules (.gitmodules)
    let sub_fixture = GitFixture::new(&[(".gitmodules", "[submodule \"x\"]\n\tpath = x\n")]);
    let sub_repo = "https://example.invalid/submodules.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "run-sub",
                    sub_repo,
                    Some(base64::encode(&sub_fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-sub",
                    sub_repo,
                    sub_fixture.head.clone(),
                    sub_fixture.tree.clone(),
                    vec!["/bin/echo".to_string(), "never".to_string()],
                    BTreeMap::new(),
                    5_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    let result = server.wait_for_result("run-sub");
    match result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(stage, RunStage::Syncing);
            assert!(reason.contains("submodule"), "{reason}");
        }
        other => panic!("expected Syncing Infrastructure for submodules, got {other:?}"),
    }

    // 3. Git LFS pointer
    let lfs_fixture = GitFixture::new(&[(
        "asset.bin",
        "version https://git-lfs.github.com/spec/v1\noid sha256:0000\nsize 123\n",
    )]);
    let lfs_repo = "https://example.invalid/lfs.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "run-lfs",
                    lfs_repo,
                    Some(base64::encode(&lfs_fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-lfs",
                    lfs_repo,
                    lfs_fixture.head.clone(),
                    lfs_fixture.tree.clone(),
                    vec!["/bin/echo".to_string(), "never".to_string()],
                    BTreeMap::new(),
                    5_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    let result = server.wait_for_result("run-lfs");
    match result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(stage, RunStage::Syncing);
            assert!(reason.contains("LFS"), "{reason}");
        }
        other => panic!("expected Syncing Infrastructure for LFS, got {other:?}"),
    }
}

#[test]
fn budget_expiry_cancel_disconnect_and_signal_death() {
    let server = TestServer::start(true, 604_800, None);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/lifecycle.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-lifecycle",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    // 1. Budget expiry
    let waiting = server.clock.watch_wait(RunWait::Child);
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-budget",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    shell_argv(WAIT_FOR_STOP),
                    BTreeMap::new(),
                    150,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    waiting.recv().unwrap();
    assert_eq!(
        server.expire_run("run-budget", 150).outcome,
        RunOutcome::BudgetExpired
    );

    // 2. Explicit cancel via POST /v1/runs/<id>/cancel
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-cancel",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    shell_argv(WAIT_FOR_STOP),
                    BTreeMap::new(),
                    30_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    // Wait until the stream shows Running, or cancel immediately.
    let (status, body) =
        server.post_json("/v1/runs/run-cancel/cancel", &RunCancelRequest::default());
    assert_eq!(status, 200, "{body}");
    let cancelled: RunCancelResponse = serde_json::from_str(&body).unwrap();
    assert!(cancelled.cancelled);
    assert_eq!(
        server.wait_for_result("run-cancel").outcome,
        RunOutcome::Cancelled
    );

    // 3. Caller disconnect on /stream cancels the run.
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-disconnect",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    shell_argv(WAIT_FOR_STOP),
                    BTreeMap::new(),
                    30_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    {
        let mut stream = TcpStream::connect(server.addr).unwrap();
        stream
            .write_all(
                b"GET /v1/runs/run-disconnect/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let mut buf = [0_u8; 64];
        let _ = stream.read(&mut buf);
        // Dropping `stream` closes the TCP connection.
    }
    assert_eq!(
        server.wait_for_result("run-disconnect").outcome,
        RunOutcome::Cancelled
    );

    // 4. Signal death (SIGKILL = 9)
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-signal",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    vec![
                        "/bin/sh".to_string(),
                        "-c".to_string(),
                        "kill -KILL $$".to_string(),
                    ],
                    BTreeMap::new(),
                    10_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    assert_eq!(
        server.wait_for_result("run-signal").outcome,
        RunOutcome::Signalled {
            signal: libc::SIGKILL
        }
    );
}

#[test]
fn refuses_env_override_and_concurrent_same_slot() {
    let server = TestServer::start(true, 604_800, None);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/slot-env.git";
    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-slot",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    // Refuses CARGO_TARGET_DIR override in env allowlist.
    for forbidden in ["CARGO_TARGET_DIR", "TMPDIR", "HOME", "PATH"] {
        let mut env = BTreeMap::new();
        env.insert(forbidden.to_string(), "/tmp/evil".to_string());
        let (status, body) = server.post_json(
            "/v1/runs/start",
            &RunStartRequest::new(
                format!("run-env-{forbidden}"),
                repo,
                fixture.head.clone(),
                fixture.tree.clone(),
                vec!["/bin/echo".to_string(), "hi".to_string()],
                env,
                5_000,
                0,
                owner(),
            ),
        );
        assert_eq!(status, 400, "{forbidden}: {body}");
        assert!(body.contains(forbidden), "{body}");
    }

    // Slot exclusivity: slot 0 active refuses second slot 0, allows slot 1.
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-slot0-a",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    shell_argv(WAIT_FOR_STOP),
                    BTreeMap::new(),
                    30_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );

    let (status, body) = server.post_json(
        "/v1/runs/start",
        &RunStartRequest::new(
            "run-slot0-b",
            repo,
            fixture.head.clone(),
            fixture.tree.clone(),
            vec!["/bin/echo".to_string(), "nope".to_string()],
            BTreeMap::new(),
            5_000,
            0,
            owner(),
        ),
    );
    assert_eq!(status, 409, "{body}");
    let err: DaemonError = serde_json::from_str(&body).unwrap();
    assert_eq!(err.error, "slot_busy");

    // Different slot (slot 1) is accepted while slot 0 is busy.
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-slot1",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    vec!["/bin/echo".to_string(), "slot1-ok".to_string()],
                    BTreeMap::new(),
                    5_000,
                    1,
                    owner(),
                ),
            )
            .0,
        202
    );
    assert_eq!(
        server.wait_for_result("run-slot1").outcome,
        RunOutcome::Exited { code: 0 }
    );

    // Clean up slot 0.
    assert_eq!(
        server
            .post_json("/v1/runs/run-slot0-a/cancel", &RunCancelRequest::default())
            .0,
        200
    );
    assert_eq!(
        server.wait_for_result("run-slot0-a").outcome,
        RunOutcome::Cancelled
    );
}

#[test]
fn run_git_https_rewrites_apply_and_preserve_caller_config() {
    let server = TestServer::start(true, 604_800, None);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/git-rewrite-run.git";
    upload_bundle(&server, "git-rewrite-upload", repo, &fixture);

    let env = BTreeMap::from([
        ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
        (
            "GIT_CONFIG_KEY_0".to_string(),
            "url.file:///.insteadOf".to_string(),
        ),
        (
            "GIT_CONFIG_VALUE_0".to_string(),
            "ssh://git@local.test/".to_string(),
        ),
    ]);
    // The local-only rewrite proves the executor preserves caller Git config.
    let local_git_url = format!("ssh://git@local.test{}", fixture.dir.display());
    let request = RunStartRequest::new(
        "git-rewrite-run",
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        vec![
            "sh".to_string(),
            "-ec".to_string(),
            "git remote add ssh-url ssh://git@github.com/rust-lang/log; \
             git remote add scp-url git@github.com:rust-lang/log; \
             test \"$(git remote get-url ssh-url)\" = https://github.com/rust-lang/log; \
             test \"$(git remote get-url scp-url)\" = https://github.com/rust-lang/log; \
             git ls-remote \"$1\" HEAD"
                .to_string(),
            "sh".to_string(),
            local_git_url,
        ],
        env,
        10_000,
        0,
        owner(),
    );
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");

    let (status, body) = server.request("GET", &result.log.location, None);
    assert_eq!(status, 200, "{body}");
    let log: RunLogResponse = serde_json::from_str(&body).unwrap();
    let output = String::from_utf8(base64::decode(&log.content_base64).unwrap()).unwrap();
    assert!(output.contains(&fixture.head), "{output}");
}

#[test]
fn workstation_default_skips_git_https_rewrites_and_keeps_cargo_cli_and_ssh_home() {
    let home_dir = TempDir::new("barged-ws-ssh-home").unwrap();
    let ssh_dir = home_dir.folder(".ssh").unwrap();
    fs::write(ssh_dir.join("id_test"), "owner-key\n").unwrap();
    let host = HostEnv {
        home: home_dir.path().to_path_buf(),
        path: std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
        user: "owner".to_string(),
        transient_units: false,
    };
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_string()),
            ..RunsConfig::default()
        },
        Some(host),
        Arc::new(NoPower),
        None,
    );
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/workstation-default.git";
    upload_bundle(&server, "ws-default-upload", repo, &fixture);

    // V1 workstation run: no GIT_CONFIG_* rewrites, CARGO_NET_GIT_FETCH_WITH_CLI=true
    // is still set, and the owner's ~/.ssh keys are accessible under $HOME.
    let v1_req = RunStartRequest::new(
        "ws-default-v1",
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        shell_argv(
            r#"
            set -eu
            test "${GIT_CONFIG_COUNT-unset}" = unset
            test "$CARGO_NET_GIT_FETCH_WITH_CLI" = "true"
            test -r "$HOME/.ssh/id_test"
            git remote add ssh-url ssh://git@github.com/rust-lang/log
            git remote add scp-url git@github.com:rust-lang/log
            test "$(git remote get-url ssh-url)" = "ssh://git@github.com/rust-lang/log"
            test "$(git remote get-url scp-url)" = "git@github.com:rust-lang/log"
            "#,
        ),
        BTreeMap::new(),
        10_000,
        0,
        owner(),
    );
    let v1_res = run_and_wait(&server, &v1_req);
    assert_eq!(v1_res.outcome, RunOutcome::Exited { code: 0 }, "{v1_res:?}");

    // V2 workstation run without relay: prepare and command both leave SSH URLs as-is.
    let mut v2_req = RunStartRequest::new(
        "ws-default-v2",
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        shell_argv(
            r#"
            set -eu
            test "${GIT_CONFIG_COUNT-unset}" = unset
            test "$(git ls-remote --get-url ssh://git@github.com/rust-lang/log)" = "ssh://git@github.com/rust-lang/log"
            test "$(git ls-remote --get-url git@github.com:rust-lang/log)" = "git@github.com:rust-lang/log"
            test -r "$HOME/.ssh/id_test"
            "#,
        ),
        BTreeMap::new(),
        10_000,
        0,
        owner(),
    );
    v2_req.version = RunVersion::V2;
    v2_req.prepare = Some(shell_argv(
        r#"
        set -eu
        test "${GIT_CONFIG_COUNT-unset}" = unset
        test "$(git ls-remote --get-url ssh://git@github.com/rust-lang/log)" = "ssh://git@github.com/rust-lang/log"
        "#,
    ));
    let v2_res = run_and_wait(&server, &v2_req);
    assert_eq!(v2_res.outcome, RunOutcome::Exited { code: 0 }, "{v2_res:?}");
}

#[test]
fn workstation_explicit_opt_in_rewrites_git_https_urls() {
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/workstation-opt-in.git";

    // Explicit `git_https_rewrite: true` rewrites default `github.com`.
    let server_true = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_string()),
            git_https_rewrite: Some(true),
            ..RunsConfig::default()
        },
        None,
        Arc::new(NoPower),
        None,
    );
    upload_bundle(&server_true, "ws-opt-in-true", repo, &fixture);
    let mut req_true = RunStartRequest::new(
        "ws-opt-in-true-run",
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        shell_argv(
            r#"
            set -eu
            test "$(git ls-remote --get-url ssh://git@github.com/rust-lang/log)" = "https://github.com/rust-lang/log"
            test "$(git ls-remote --get-url git@github.com:rust-lang/log)" = "https://github.com/rust-lang/log"
            "#,
        ),
        BTreeMap::new(),
        10_000,
        0,
        owner(),
    );
    req_true.version = RunVersion::V2;
    let res_true = run_and_wait(&server_true, &req_true);
    assert_eq!(
        res_true.outcome,
        RunOutcome::Exited { code: 0 },
        "{res_true:?}"
    );

    // Explicit `git_https_rewrite_hosts` rewrites configured hosts even when `git_https_rewrite` is omitted.
    let server_hosts = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_string()),
            git_https_rewrite_hosts: Some(vec!["corp.example".to_string()]),
            ..RunsConfig::default()
        },
        None,
        Arc::new(NoPower),
        None,
    );
    upload_bundle(&server_hosts, "ws-opt-in-hosts", repo, &fixture);
    let req_hosts = RunStartRequest::new(
        "ws-opt-in-hosts-run",
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        shell_argv(
            r#"
            set -eu
            test "$CARGO_NET_GIT_FETCH_WITH_CLI" = "true"
            test "$(git ls-remote --get-url ssh://git@corp.example/org/app)" = "https://corp.example/org/app"
            test "$(git ls-remote --get-url git@corp.example:org/app)" = "https://corp.example/org/app"
            test "$(git ls-remote --get-url ssh://git@github.com/rust-lang/log)" = "ssh://git@github.com/rust-lang/log"
            "#,
        ),
        BTreeMap::new(),
        10_000,
        0,
        owner(),
    );
    let res_hosts = run_and_wait(&server_hosts, &req_hosts);
    assert_eq!(
        res_hosts.outcome,
        RunOutcome::Exited { code: 0 },
        "{res_hosts:?}"
    );
}

#[test]
fn missing_rustup_reports_toolchain_infrastructure() {
    let empty_env = HostEnv {
        home: PathBuf::from("/nonexistent/barge-no-rustup"),
        path: "/usr/bin:/bin".to_string(),
        user: "nobody".to_string(),
        transient_units: false,
    };
    let server = TestServer::start(true, 604_800, Some(empty_env));
    let fixture = GitFixture::new(&[(
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"1.100.0\"\n",
    )]);
    let repo = "https://example.invalid/toolchain-missing.git";

    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "run-tc",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-tc",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    vec!["/bin/echo".to_string(), "never".to_string()],
                    BTreeMap::new(),
                    5_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    let result = server.wait_for_result("run-tc");
    match result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(stage, RunStage::Toolchain);
            assert!(reason.contains("rust toolchain unavailable"), "{reason}");
        }
        other => panic!("expected Toolchain Infrastructure, got {other:?}"),
    }
}

#[test]
fn background_descendant_holding_stdout_expires_on_budget() {
    let server = TestServer::start(true, 604_800, None);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/bg-descendant.git";

    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-bg",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    let waiting = server.clock.watch_wait(RunWait::Output);
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-bg-stdout",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    vec![
                        "/bin/sh".to_string(),
                        "-c".to_string(),
                        format!("({WAIT_FOR_STOP}) & echo hi"),
                    ],
                    BTreeMap::new(),
                    250,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );

    // The leader has exited and its descendant is still holding stdout open.
    waiting.recv().unwrap();
    let result = server.expire_run("run-bg-stdout", 250);
    assert_eq!(result.outcome, RunOutcome::BudgetExpired);
}

#[test]
fn stalled_toolchain_probe_respects_budget_and_cancel() {
    use std::os::unix::fs::PermissionsExt;

    let bin_temp = TempDir::new("barged-fake-rustc").unwrap();
    let fake_rustc = bin_temp.child("rustc");
    fs::write(&fake_rustc, format!("#!/bin/sh\n{WAIT_FOR_STOP}\n")).unwrap();
    fs::set_permissions(&fake_rustc, fs::Permissions::from_mode(0o755)).unwrap();

    let host_env = HostEnv {
        home: bin_temp.child("home"),
        path: format!("{}:/usr/bin:/bin", bin_temp.path().display()),
        user: "tester".to_string(),
        transient_units: false,
    };
    let server = TestServer::start(true, 604_800, Some(host_env));
    let fixture = GitFixture::new(&[(
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"1.100.0\"\n",
    )]);
    let repo = "https://example.invalid/stalled-tc.git";

    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "seed-tc-stall",
                    repo,
                    Some(base64::encode(&fixture.bundle)),
                    None,
                ),
            )
            .0,
        200
    );

    // 1. Stalled toolchain probe expires on budget as Infrastructure at Toolchain.
    let waiting = server.clock.watch_wait(RunWait::Child);
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-tc-budget",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    vec!["/bin/echo".to_string(), "never".to_string()],
                    BTreeMap::new(),
                    200,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    waiting.recv().unwrap();
    let result = server.expire_run("run-tc-budget", 200);
    match result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(stage, RunStage::Toolchain);
            assert!(reason.contains("budget"), "{reason}");
        }
        other => panic!("expected Toolchain Infrastructure on budget expiry, got {other:?}"),
    }

    // 2. Cancel while the real toolchain probe is running.
    let waiting = server.clock.watch_wait(RunWait::Child);
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-tc-cancel",
                    repo,
                    fixture.head.clone(),
                    fixture.tree.clone(),
                    vec!["/bin/echo".to_string(), "never".to_string()],
                    BTreeMap::new(),
                    30_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );
    waiting.recv().unwrap();
    let (status, _) = server.post_json(
        "/v1/runs/run-tc-cancel/cancel",
        &RunCancelRequest::default(),
    );
    assert_eq!(status, 200);
    assert_eq!(
        server.wait_for_result("run-tc-cancel").outcome,
        RunOutcome::Cancelled
    );
}

#[test]
fn stalled_upload_mid_body_does_not_block_state_endpoint() {
    let server = TestServer::start(true, 604_800, None);

    let fixture = GitFixture::new(&[("a.txt", "upload body")]);
    let upload = RunUploadRequest::new(
        "stalled-upload",
        "https://example.invalid/stalled-upload.git",
        Some(base64::encode(&fixture.bundle)),
        None,
    );
    let body = serde_json::to_vec(&upload).unwrap();

    let mut stalled = TcpStream::connect(server.addr).unwrap();
    write!(
        stalled,
        "POST /v1/runs/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    stalled.write_all(&body[..1]).unwrap();

    // The state response must arrive while the upload is still waiting on its
    // body. Completing the upload successfully rules out timeout or rejection.
    let (status, state) = server.request("GET", "/v1/state", None);
    assert_eq!(status, 200, "{state}");
    stalled.write_all(&body[1..]).unwrap();
    let mut response = String::new();
    stalled.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
}

#[test]
fn finished_stream_replays_from_log_and_wrong_repo_patch_is_refused() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let (patch, dirty_tree) = fixture.make_patch("hello.txt", "patched\n");
    let repo_a = "https://example.invalid/repo-a.git";
    let repo_b = "https://example.invalid/repo-b.git";

    assert_eq!(
        server
            .post_json(
                "/v1/runs/upload",
                &RunUploadRequest::new(
                    "run-replay",
                    repo_a,
                    Some(base64::encode(&fixture.bundle)),
                    Some(base64::encode(&patch)),
                ),
            )
            .0,
        200
    );

    // Starting run-replay against repo_b refuses with 400 and preserves the staged patch.
    let (status, body) = server.post_json(
        "/v1/runs/start",
        &RunStartRequest::new(
            "run-replay",
            repo_b,
            fixture.head.clone(),
            dirty_tree.clone(),
            vec!["/bin/cat".to_string(), "hello.txt".to_string()],
            BTreeMap::new(),
            5_000,
            0,
            owner(),
        ),
    );
    assert_eq!(status, 400, "{body}");

    // Starting against repo_a succeeds using the preserved staged patch.
    assert_eq!(
        server
            .post_json(
                "/v1/runs/start",
                &RunStartRequest::new(
                    "run-replay",
                    repo_a,
                    fixture.head.clone(),
                    dirty_tree.clone(),
                    vec!["/bin/cat".to_string(), "hello.txt".to_string()],
                    BTreeMap::new(),
                    5_000,
                    0,
                    owner(),
                ),
            )
            .0,
        202
    );

    // Wait for completion BEFORE attaching /stream so the in-memory event buffer
    // has already been dropped; /stream must still replay from the retained log.
    let result = server.wait_for_result("run-replay");
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });

    let (status, events) = server.stream_events("/v1/runs/run-replay/stream");
    assert_eq!(status, 200);
    let output_text: String = events
        .iter()
        .filter_map(|e| match &e.event {
            RunStreamEventKind::Output { data_base64, .. } => {
                Some(String::from_utf8(base64::decode(data_base64).unwrap()).unwrap())
            }
            _ => None,
        })
        .collect();
    assert!(output_text.contains("patched"), "{output_text}");
    assert!(events
        .iter()
        .any(|e| matches!(e.event, RunStreamEventKind::Finished { .. })));

    // Reusing the same request_id while its log is retained is refused with 409.
    let (status, body) = server.post_json(
        "/v1/runs/start",
        &RunStartRequest::new(
            "run-replay",
            repo_a,
            fixture.head.clone(),
            fixture.tree.clone(),
            vec!["/bin/echo".to_string(), "dup".to_string()],
            BTreeMap::new(),
            5_000,
            0,
            owner(),
        ),
    );
    assert_eq!(status, 409, "{body}");
}

#[test]
fn unpaired_lan_uploads_are_rejected_pre_body_and_concurrent_uploads_are_capped() {
    // 1. On LAN mode, unpaired upload connections are rejected with 401 before
    // buffering the body, so many concurrent stalled unpaired connections
    // neither buffer nor consume off-loop concurrency slots.
    let temp = TempDir::new("barged-lan-upload-cap").unwrap();
    let state_dir = temp.child("barged-state");
    let barge_state = temp.child("barge-state");
    let volume_mount = temp.child("volume");
    fs::create_dir_all(&volume_mount).unwrap();

    let fake_os = Arc::new(FakeOs::with_volume(
        &volume_mount,
        "11111111-2222-3333-4444-555555555555",
        50 << 30,
    ));
    let barge = Barge::open_with(&barge_state, fake_os, Arc::new(BargeClock::new(1_000))).unwrap();
    barge
        .register_volume(
            VolumeRegistration::new("Builds", &volume_mount)
                .reserve_bytes(1 << 30)
                .floor_bytes(64 << 20),
        )
        .unwrap();
    let key = [7; 32];
    let key_file = temp.child("lan.key");
    auth::write_key(&key_file, &auth::hex(&key)).unwrap();
    let config_json = serde_json::json!({
        "listen": "127.0.0.1:0",
        "mode": "lan",
        "key_file": key_file,
        "state_dir": state_dir,
        "runs": {
            "enabled": true,
            "mode": "managed",
            "volume": "Builds",
            "barge_state_dir": barge_state,
            "isolation": "none",
        }
    });
    let config = Config::parse(&serde_json::to_vec(&config_json).unwrap()).unwrap();
    let clock = Arc::new(AtomicClock::new(1_700_000_000_000));
    let controller = PowerController::new(Arc::new(NoPower), clock.clone());
    let run_manager =
        RunManager::new(&config.runs, "lan-pc".to_string(), clock.clone()).with_barge(barge);
    let daemon = Daemon::new(&config, controller, Arc::new(FixedPeer(None)), clock)
        .unwrap()
        .with_runs(Arc::new(run_manager));
    let listener = daemon.bind().unwrap();
    let lan_addr = listener.local_addr().unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&running);
    let handle = thread::spawn(move || daemon.serve(listener, &flag).unwrap());

    for path in ["/v1/runs/upload", source_upload::PATH]
        .into_iter()
        .cycle()
        .take(8)
    {
        let mut conn = TcpStream::connect(lan_addr).unwrap();
        // Send headers claiming a large body, without sending the body.
        write!(
            conn,
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n",
        ).unwrap();
        conn.flush().unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 401 "),
            "expected immediate 401 before buffering body, got: {resp}"
        );
    }

    let fixture = GitFixture::new(&[("a.txt", "LAN upload")]);
    let metadata = RunSourceUpload {
        schema: source_upload::SCHEMA.to_owned(),
        request_id: "lan-stream-upload".into(),
        repo: "lan-stream.git".into(),
        source: RunSourceEncoding::Bundle {},
        source_bytes: fixture.bundle.len() as u64,
        patch_bytes: 0,
    };
    let body = binary_body(&metadata, &fixture.bundle, &[]);
    let digest = auth::hex(&Sha256::digest(&body));
    let signed = |body: &[u8], nonce: &str| {
        let timestamp = "1700000000";
        let signature =
            auth::sign_digest(&key, "POST", source_upload::PATH, timestamp, nonce, &digest)
                .unwrap();
        request_at(
            lan_addr,
            "POST",
            source_upload::PATH,
            body,
            &[
                (source_upload::SHA256_HEADER, &digest),
                (auth::NONCE, nonce),
                (auth::TIMESTAMP, timestamp),
                (auth::SIGNATURE, &signature),
            ],
        )
    };
    let (status, first) = signed(&body, &"01".repeat(16));
    assert_eq!(status, 200, "{first}");
    let receipt: RunUploadResponse = serde_json::from_str(&first).unwrap();
    assert!(receipt.bundle_applied);
    assert_eq!(signed(&body, &"01".repeat(16)).0, 401);
    assert_eq!(signed(&body, &"02".repeat(16)), (200, first));
    let mut altered = body;
    *altered.last_mut().unwrap() ^= 1;
    let (status, body) = signed(&altered, &"03".repeat(16));
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("SHA-256 mismatch"), "{body}");

    // An older client signs its JSON upload over the body alone, which is
    // accepted only after it has signed a `have` from the same address.
    let post = |path: &str, document: &[u8], nonce: &str| {
        let timestamp = "1700000000";
        let signature = auth::sign(&key, "POST", path, timestamp, nonce, document).unwrap();
        request_at(
            lan_addr,
            "POST",
            path,
            document,
            &[
                (auth::NONCE, nonce),
                (auth::TIMESTAMP, timestamp),
                (auth::SIGNATURE, &signature),
            ],
        )
    };
    let upload = serde_json::to_vec(&RunUploadRequest::new(
        "older-upload",
        "older.git",
        Some(base64::encode(&fixture.bundle)),
        None,
    ))
    .unwrap();
    assert_eq!(post("/v1/runs/upload", &upload, &"04".repeat(16)).0, 401);
    let have = serde_json::to_vec(&RunHaveRequest::new(
        "older.git",
        vec![fixture.head.clone()],
    ))
    .unwrap();
    assert_eq!(post("/v1/runs/have", &have, &"05".repeat(16)).0, 200);
    let (status, body) = post("/v1/runs/upload", &upload, &"06".repeat(16));
    assert_eq!(status, 200, "{body}");

    // The grant that `have` left does not let a forged digest through: the
    // request is refused with its body still unsent.
    let mut forged = TcpStream::connect(lan_addr).unwrap();
    forged
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write!(
        forged,
        "POST /v1/runs/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1000000\r\n{}: 1700000000\r\n{}: {}\r\n{}: {}\r\n{}: {}\r\n\r\n",
        auth::TIMESTAMP,
        auth::NONCE,
        "07".repeat(16),
        auth::SIGNATURE,
        "00".repeat(32),
        source_upload::SHA256_HEADER,
        "00".repeat(32),
    )
    .unwrap();
    let mut refusal = String::new();
    forged.read_to_string(&mut refusal).unwrap();
    assert!(refusal.starts_with("HTTP/1.1 401 "), "{refusal}");

    running.store(false, Ordering::SeqCst);
    handle.join().unwrap();

    // 2. One source holds at most three of the upload slots; its next upload
    // gets 503 while /v1/state still answers 200.
    let server = TestServer::start(true, 604_800, None);
    let mut held = Vec::new();
    for _ in 0..4 {
        let mut s = TcpStream::connect(server.addr).unwrap();
        s.write_all(
            b"POST /v1/runs/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100000\r\n\r\n{\"p\":",
        )
        .unwrap();
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        held.push(s);
    }

    // Workers admit these in no fixed order, so one of the four is refused and
    // its answer shows that the other three now hold their slots.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut refusal = [0; 12];
    while !held.iter_mut().any(|s| s.read_exact(&mut refusal).is_ok()) {
        assert!(Instant::now() < deadline, "no upload was refused");
    }
    assert_eq!(&refusal, b"HTTP/1.1 503");

    let (status, body) = server.request("POST", "/v1/runs/upload", Some(b"{}"));
    assert_eq!(
        status, 503,
        "expected rejection above the per-source upload cap: {body}"
    );

    let (status, body) = server.request("GET", "/v1/state", None);
    assert_eq!(status, 200, "{body}");
    drop(held);
}

fn output(path: &str, max_bytes: u64) -> OutputSpec {
    OutputSpec {
        path: path.to_owned(),
        max_bytes,
    }
}

fn sha_of(bytes: &[u8]) -> String {
    format!("sha256:{}", auth::hex(&Sha256::digest(bytes)))
}

fn collected(path: &str, bytes: &[u8]) -> OutputRecord {
    OutputRecord {
        path: path.to_owned(),
        status: OutputStatus::Collected,
        bytes: Some(bytes.len() as u64),
        sha256: Some(sha_of(bytes)),
    }
}

fn with_status(path: &str, status: OutputStatus) -> OutputRecord {
    OutputRecord {
        path: path.to_owned(),
        status,
        bytes: None,
        sha256: None,
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .unwrap()
}

/// A run whose command is `/bin/sh -c <script> <args>`, so a test can write
/// files into the checkout the command runs in.
fn shell_run(
    request_id: &str,
    repo: &str,
    fixture: &GitFixture,
    script: &str,
    args: &[&str],
    outputs: Vec<OutputSpec>,
    total: Option<u64>,
) -> RunStartRequest {
    let mut command = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
    command.extend(args.iter().map(|arg| arg.to_string()));
    let mut request = RunStartRequest::new(
        request_id,
        repo,
        fixture.head.clone(),
        fixture.tree.clone(),
        command,
        BTreeMap::new(),
        10_000,
        0,
        owner(),
    );
    request.outputs = outputs;
    request.outputs_max_bytes = total;
    request
}

fn upload_bundle(server: &TestServer, request_id: &str, repo: &str, fixture: &GitFixture) {
    let (status, body) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            request_id,
            repo,
            Some(base64::encode(&fixture.bundle)),
            None,
        ),
    );
    assert_eq!(status, 200, "{body}");
}

fn run_and_wait(server: &TestServer, request: &RunStartRequest) -> RunResult {
    let (status, body) = server.post_json("/v1/runs/start", request);
    assert_eq!(status, 202, "{body}");
    server.wait_for_result(&request.request_id)
}

fn shell_argv(script: &str) -> Vec<String> {
    ["/bin/sh", "-c", script].map(str::to_owned).into()
}

#[test]
fn v2_prepare_and_command_share_places_and_stream_in_order() {
    let host = HostEnv {
        home: PathBuf::from("/tmp/barge-test-home"),
        path: "/usr/bin:/bin".into(),
        user: "barge-test-user".into(),
        transient_units: false,
    };
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            volume: Some("Builds".into()),
            env: BTreeMap::from([
                ("PATH".into(), "/opt/run-tools:/usr/bin:/bin".into()),
                ("OPERATOR_VALUE".into(), "fixed".into()),
                (
                    "OPERATOR_PLACE_VALUE".into(),
                    "$BARGE_CACHE_DIR/operator".into(),
                ),
            ]),
            ..RunsConfig::default()
        },
        Some(host),
        Arc::new(NoPower),
        None,
    );
    let repo = "https://example.invalid/generic-places.git";
    let fixture = GitFixture::new(&[
        ("a.txt", "source\n"),
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"never-probe-this\"\n",
        ),
    ]);
    upload_bundle(&server, "seed-generic", repo, &fixture);

    let mut request = sleep_run("generic-places", repo, &fixture, 0, 10_000);
    request.required_labels.push("not-configured".into());
    let (status, body) = server.post_json("/v1/runs/start", &request);
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        serde_json::from_str::<DaemonError>(&body).unwrap().error,
        "labels_mismatch"
    );
    request.required_labels.clear();
    request.version = RunVersion::V2;
    request.env.insert("OPERATOR_VALUE".into(), "caller".into());
    request.env.insert(
        "BUN_INSTALL_CACHE_DIR".into(),
        "$BARGE_SHARED_CACHE_DIR/bun".into(),
    );
    request.env.insert(
        "CARGO_TARGET_DIR".into(),
        "${BARGE_CACHE_DIR}/target".into(),
    );
    request.env.insert(
        "PLACE_BOUNDARY".into(),
        "$BARGE_CACHE_DIR_EXTRA/$OTHER_VAR".into(),
    );
    request
        .env
        .insert("TARGET_LITERAL".into(), "$BARGE_CACHE_DIR/target".into());
    // Hold the prepare phase until the test stream is attached. A fast host
    // can finish the whole run before an ungated attach is accepted, and a
    // stream opened after finish replays only the log, with no stage events.
    let stream_attached = server._temp.child("stream-attached-generic");
    request.env.insert(
        "STREAM_ATTACHED".into(),
        stream_attached.to_str().unwrap().into(),
    );
    request.prepare = Some(shell_argv(
        r#"
        set -eu
        while [ ! -f "$STREAM_ATTACHED" ]; do sleep 0.01; done
        test a.txt -ef "$BARGE_WORK_DIR/a.txt"
        test "$BARGE_SCRATCH_DIR" = "$TMPDIR"
        test "$TMPDIR" = "$TMP"
        test "$TMP" = "$TEMP"
        test "$PATH" = /opt/run-tools:/usr/bin:/bin
        test "$OPERATOR_VALUE" = fixed
        test "$OPERATOR_PLACE_VALUE" = '$BARGE_CACHE_DIR/operator'
        test "$BUN_INSTALL_CACHE_DIR" = "$BARGE_SHARED_CACHE_DIR/bun"
        test "$CARGO_TARGET_DIR" = "$BARGE_CACHE_DIR/target"
        test "$PLACE_BOUNDARY" = '$BARGE_CACHE_DIR_EXTRA/$OTHER_VAR'
        test "$SEALED_PLACE_SECRET" = '$BARGE_CACHE_DIR/secret'
        test "$TARGET_LITERAL" = "$BARGE_CACHE_DIR/target"
        test "${CARGO_NET_GIT_FETCH_WITH_CLI-unset}" = unset
        test "${CARGO_NET_OFFLINE-unset}" = unset
        test "$GIT_CONFIG_COUNT" = 2
        test "$GIT_CONFIG_VALUE_0" = ssh://git@github.com/
        test "$GIT_CONFIG_VALUE_1" = git@github.com:
        printf 'prepared\n' > "$BARGE_WORK_DIR/ready"
        touch "$BARGE_SCRATCH_DIR/ready" "$BARGE_CACHE_DIR/warm" "$BARGE_SHARED_CACHE_DIR/shared"
        printf 'prepare\n'
    "#,
    ));
    request.command = shell_argv(
        r#"
        set -eu
        test "$OPERATOR_VALUE" = fixed
        test "$OPERATOR_PLACE_VALUE" = '$BARGE_CACHE_DIR/operator'
        test "$BUN_INSTALL_CACHE_DIR" = "$BARGE_SHARED_CACHE_DIR/bun"
        test "$CARGO_TARGET_DIR" = "$BARGE_CACHE_DIR/target"
        test "$PLACE_BOUNDARY" = '$BARGE_CACHE_DIR_EXTRA/$OTHER_VAR'
        test "$SEALED_PLACE_SECRET" = '$BARGE_CACHE_DIR/secret'
        test -f ready
        test -f "$BARGE_SCRATCH_DIR/ready"
        test -f "$BARGE_CACHE_DIR/warm"
        test -f "$BARGE_SHARED_CACHE_DIR/shared"
        printf 'command\n%s\n' "$BARGE_SCRATCH_DIR"
    "#,
    );
    let secrets = vec![ResolvedSecret {
        name: "place_literal".into(),
        phases: vec![RunPhase::Prepare, RunPhase::Command],
        present: SecretPresentation::Env("SEALED_PLACE_SECRET".into()),
        value: Zeroizing::new("$BARGE_CACHE_DIR/secret".into()),
    }];
    let request_digest = request.request_digest();
    let seal_context = SealContext {
        purpose: SEAL_PURPOSE_RUN_SECRETS,
        run_id: &request.request_id,
        machine_id: &server.machine_id,
        request_digest: &request_digest,
    };
    request.sealed_secrets =
        Some(seal_json(&server.sealing_public_key, &seal_context, &secrets).unwrap());
    let (status, body) = server.post_json("/v1/runs/start", &request);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (status, events) = server.stream_events_after_attach(&started.stream_path, || {
        fs::write(&stream_attached, []).unwrap();
    });
    assert_eq!(status, 200);
    let mut stages = Vec::new();
    let mut prepare_output = Vec::new();
    let mut command_output = Vec::new();
    for event in events {
        match event.event {
            RunStreamEventKind::Stage { stage } => stages.push(stage),
            RunStreamEventKind::Output { data_base64, .. } => {
                let output = if stages.last() == Some(&RunStage::Preparing) {
                    &mut prepare_output
                } else {
                    &mut command_output
                };
                output.extend(base64::decode(&data_base64).unwrap());
            }
            _ => {}
        }
    }
    assert_eq!(
        stages,
        [RunStage::Syncing, RunStage::Preparing, RunStage::Running]
    );
    assert_eq!(prepare_output, b"prepare\n");
    let command_output = String::from_utf8(command_output).unwrap();
    let scratch = command_output.strip_prefix("command\n").unwrap().trim_end();
    let result = server.wait_for_result(&request.request_id);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(result.mode, Some(RunMode::Managed));
    assert_eq!(result.failed_stage, None);
    assert!(result.toolchain.is_none());
    assert!(Path::new(scratch).starts_with(&server.volume_mount));
    assert!(!Path::new(scratch).exists());
    let (status, body) = server.request("GET", &result.log.location, None);
    assert_eq!(status, 200, "{body}");
    let log: RunLogResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        base64::decode(&log.content_base64).unwrap(),
        format!("prepare\n{command_output}").as_bytes()
    );

    request.request_id = "generic-warm-slot".into();
    request.sealed_secrets = None;
    request.prepare = None;
    request
        .env
        .insert("CARGO_TARGET_DIR".into(), "/caller/target".into());
    request.command = shell_argv(
        r#"set -eu
        test -f "$BARGE_CACHE_DIR/warm"
        test ! -e "$BARGE_SCRATCH_DIR/ready"
        test "$CARGO_TARGET_DIR" = /caller/target
    "#,
    );
    assert_eq!(
        run_and_wait(&server, &request).outcome,
        RunOutcome::Exited { code: 0 }
    );

    request.request_id = "generic-other-slot".into();
    request.slot = 1;
    request.command = shell_argv(
        r#"set -eu
        test ! -e "$BARGE_CACHE_DIR/warm"
        test -f "$BARGE_SHARED_CACHE_DIR/shared"
    "#,
    );
    assert_eq!(
        run_and_wait(&server, &request).outcome,
        RunOutcome::Exited { code: 0 }
    );

    // Version 1 still gets the fixed operator environment.
    request.request_id = "legacy-operator-env".into();
    request.version = RunVersion::V1;
    request.env.remove("CARGO_TARGET_DIR");
    request.repo = "https://example.invalid/legacy-operator-env.git".into();
    let fixture = GitFixture::new(&[("a.txt", "source\n")]);
    upload_bundle(&server, "seed-legacy-env", &request.repo, &fixture);
    request.base = fixture.head;
    request.expected_tree = fixture.tree;
    request.command = shell_argv(
        r#"test "$OPERATOR_VALUE" = fixed &&
        test "$PATH" = /opt/run-tools:/usr/bin:/bin &&
        test -d "$CARGO_TARGET_DIR" &&
        test "$TARGET_LITERAL" = '$BARGE_CACHE_DIR/target'"#,
    );
    assert_eq!(
        run_and_wait(&server, &request).outcome,
        RunOutcome::Exited { code: 0 }
    );
}

#[test]
fn v2_prepare_failure_cancel_and_budget_end_the_run_before_command() {
    let server = TestServer::start(true, 60, None);
    let repo = "https://example.invalid/prepare-stops.git";
    let fixture = GitFixture::new(&[("a.txt", "source\n")]);
    upload_bundle(&server, "seed-prepare-stops", repo, &fixture);
    let mut request = sleep_run("prepare-failed", repo, &fixture, 0, 20_000);
    let ready = server._temp.child("ready");
    let stream_attached = server._temp.child("stream-attached");
    request.env.insert(
        "STREAM_ATTACHED".into(),
        stream_attached.to_str().unwrap().into(),
    );
    let command_started = server._temp.child("command-started");
    request
        .env
        .insert("READY".into(), ready.to_str().unwrap().into());
    request.env.insert(
        "COMMAND_STARTED".into(),
        command_started.to_str().unwrap().into(),
    );
    request.version = RunVersion::V2;
    request.command = shell_argv(r#"touch "$COMMAND_STARTED""#);
    request.prepare = Some(shell_argv(
        r#"while [ ! -f "$STREAM_ATTACHED" ]; do sleep 0.01; done
        printf '%s\n' "$BARGE_SCRATCH_DIR" > "$READY"; exit 37"#,
    ));

    let (status, body) = server.post_json("/v1/runs/start", &request);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (status, events) = server.stream_events_after_attach(&started.stream_path, || {
        fs::write(stream_attached, []).unwrap();
    });
    assert_eq!(status, 200);
    let stages: Vec<_> = events
        .iter()
        .filter_map(|event| match event.event {
            RunStreamEventKind::Stage { stage } => Some(stage),
            _ => None,
        })
        .collect();
    assert_eq!(stages, [RunStage::Syncing, RunStage::Preparing]);
    let result = server.wait_for_result(&request.request_id);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 37 });
    assert_eq!(result.failed_stage, Some(RunStage::Preparing));
    assert!(!command_started.exists());
    assert!(!Path::new(fs::read_to_string(&ready).unwrap().trim_end()).exists());

    fs::remove_file(&ready).unwrap();
    request.request_id = "prepare-cancelled".into();
    request.prepare = Some(shell_argv(&format!(
        r#"printf '%s\n' "$BARGE_SCRATCH_DIR" > "$READY"; echo prepare-ready; {WAIT_FOR_STOP}"#,
    )));
    let (status, body) = server.post_json("/v1/runs/start", &request);
    assert_eq!(status, 202, "{body}");
    let _prepare_stream = wait_for_stream_output(server.addr, "prepare-cancelled", "prepare-ready");
    let scratch = PathBuf::from(fs::read_to_string(ready).unwrap().trim_end());
    assert!(scratch.is_dir());
    let (status, body) = server.post_json(
        "/v1/runs/prepare-cancelled/cancel",
        &RunCancelRequest::default(),
    );
    assert_eq!(status, 200, "{body}");
    let result = server.wait_for_result(&request.request_id);
    assert_eq!(result.outcome, RunOutcome::Cancelled);
    assert_eq!(result.failed_stage, Some(RunStage::Preparing));
    assert!(!command_started.exists());
    assert!(!scratch.exists());

    request.request_id = "prepare-timeout".into();
    request.budget_ms = 150;
    let waiting = server.clock.watch_wait(RunWait::Child);
    let (status, body) = server.post_json("/v1/runs/start", &request);
    assert_eq!(status, 202, "{body}");
    waiting.recv().unwrap();
    let result = server.expire_run(&request.request_id, request.budget_ms);
    assert_eq!(result.outcome, RunOutcome::BudgetExpired);
    assert_eq!(result.failed_stage, Some(RunStage::Preparing));
    assert!(!command_started.exists());
}

#[test]
fn unsupported_phase_options_and_reserved_places_are_refused() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("a.txt", "source\n")]);
    let mut request = sleep_run("invalid-phases", "repo", &fixture, 0, 150);
    let assert_refused = |request: &RunStartRequest, message: &str| {
        let (status, body) = server.post_json("/v1/runs/start", request);
        assert_eq!(status, 400, "{body}");
        assert!(body.contains(message), "{body}");
    };
    request.prepare = Some(vec!["fetch".into()]);
    assert_refused(&request, "require run version 2");
    request.version = RunVersion::V2;
    request.prepare = Some(vec![]);
    assert_refused(&request, "prepare argv must not be empty");
    request.prepare = None;
    request.command_offline = true;
    assert_refused(&request, "command_offline requires a configured runs.image");
    request.command_offline = false;
    request
        .env
        .insert("BARGE_CACHE_DIR".into(), "/caller/cache".into());
    assert_refused(&request, "BARGE_CACHE_DIR");
}

/// Every file under `dir` whose name ends with `suffix`.
fn files_ending_with(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.to_string_lossy().ends_with(suffix) {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn quiet_run_stream_sends_keepalive() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("a.txt", "ok\n")]);
    let repo = "https://example.invalid/keepalive.git";
    upload_bundle(&server, "quiet", repo, &fixture);
    let release = server._temp.child("quiet-release");
    let mut request = shell_run(
        "quiet",
        repo,
        &fixture,
        r#"while [ ! -f "$RELEASE" ]; do sleep 0.05; done"#,
        &[],
        vec![],
        None,
    );
    request
        .env
        .insert("RELEASE".into(), release.to_str().unwrap().into());
    request.budget_ms = 30_000;
    let (status, body) = server.post_json("/v1/runs/start", &request);
    assert_eq!(status, 202, "{body}");
    let start: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (status, mut reader) = open_run_stream(server.addr, &start.stream_path);
    assert_eq!(status, 200);
    let mut events = Vec::new();
    let mut syncing_events = 0;
    while let Some(event) = read_stream_event(&mut reader) {
        if matches!(
            event.event,
            RunStreamEventKind::Stage {
                stage: RunStage::Syncing
            }
        ) {
            syncing_events += 1;
            if syncing_events == 2 {
                fs::write(&release, []).unwrap();
            }
        }
        events.push(event);
    }
    assert!(
        events
            .iter()
            .filter(|event| matches!(
                event.event,
                RunStreamEventKind::Stage {
                    stage: RunStage::Syncing
                }
            ))
            .count()
            >= 2
    );
    assert!(events.windows(2).all(|pair| pair[1].seq == pair[0].seq + 1));
    assert!(matches!(
        events.last().unwrap().event,
        RunStreamEventKind::Finished { .. }
    ));
}

#[test]
fn declared_outputs_are_collected_after_a_failed_run_and_served_with_their_digest() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let repo = "https://example.invalid/outputs-collected.git";
    upload_bundle(&server, "upload-collected", repo, &fixture);

    let request = shell_run(
        "run-collected",
        repo,
        &fixture,
        "printf 'BIN-PAYLOAD' > app.bin; printf '{\"ok\":true}' > receipt.json; exit 3",
        &[],
        vec![output("app.bin", 1024), output("receipt.json", 1024)],
        Some(4096),
    );
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 3 });
    let payload: &[u8] = b"BIN-PAYLOAD";
    let receipt: &[u8] = b"{\"ok\":true}";
    assert_eq!(
        result.outputs,
        vec![
            collected("app.bin", payload),
            collected("receipt.json", receipt)
        ]
    );

    let (status, headers, body) = server.get_raw("/v1/runs/outputs/run-collected/0");
    assert_eq!(status, 200);
    assert_eq!(body, payload);
    assert_eq!(
        header(&headers, "content-length"),
        payload.len().to_string()
    );
    assert_eq!(header(&headers, RUN_OUTPUT_SHA256_HEADER), sha_of(payload));

    let (status, _, body) = server.get_raw("/v1/runs/outputs/run-collected/1");
    assert_eq!(status, 200);
    assert_eq!(body, receipt);
    assert_eq!(server.get_raw("/v1/runs/outputs/run-collected/2").0, 404);
    assert_eq!(server.get_raw("/v1/runs/outputs/run-collected/one").0, 404);
}

#[test]
fn each_undeliverable_output_gets_its_own_status_and_the_run_outcome_is_unchanged() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let repo = "https://example.invalid/outputs-statuses.git";
    upload_bundle(&server, "upload-statuses", repo, &fixture);

    // A file outside the work tree, which a symlink in the tree points at.
    let secret = server._temp.child("secret.txt");
    fs::write(&secret, "outside the tree").unwrap();
    let script = concat!(
        "printf ok > ok.bin;",
        "head -c 300 /dev/zero > big.bin;",
        "mkdir dir.d;",
        "ln -s \"$0\" escape.bin;",
        "ln -s ok.bin link.bin;",
    );
    let request = shell_run(
        "run-statuses",
        repo,
        &fixture,
        script,
        &[secret.to_str().unwrap()],
        vec![
            output("ok.bin", 100),
            output("big.bin", 100),
            output("dir.d", 100),
            output("escape.bin", 100),
            output("missing.bin", 100),
            output("link.bin", 100),
        ],
        Some(1000),
    );
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(
        result.outputs,
        vec![
            collected("ok.bin", b"ok"),
            with_status("big.bin", OutputStatus::TooLarge),
            with_status("dir.d", OutputStatus::NotRegular),
            with_status("escape.bin", OutputStatus::OutsideTree),
            with_status("missing.bin", OutputStatus::Missing),
            with_status("link.bin", OutputStatus::NotRegular),
        ]
    );
    assert_eq!(server.get_raw("/v1/runs/outputs/run-statuses/0").0, 200);
    assert_eq!(server.get_raw("/v1/runs/outputs/run-statuses/1").0, 404);
}

#[test]
fn the_total_cap_marks_the_file_that_crosses_it_and_every_later_one_too_large() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let repo = "https://example.invalid/outputs-total.git";
    upload_bundle(&server, "upload-total", repo, &fixture);

    // The third file would fit in what is left, but the cap is already spent.
    let request = shell_run(
        "run-total",
        repo,
        &fixture,
        "head -c 60 /dev/zero > a.bin; head -c 60 /dev/zero > b.bin; head -c 10 /dev/zero > c.bin",
        &[],
        vec![
            output("a.bin", 100),
            output("b.bin", 100),
            output("c.bin", 100),
        ],
        Some(100),
    );
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(
        result.outputs,
        vec![
            collected("a.bin", &[0_u8; 60]),
            with_status("b.bin", OutputStatus::TooLarge),
            with_status("c.bin", OutputStatus::TooLarge),
        ]
    );
}

#[test]
fn requests_with_bad_outputs_are_refused_before_the_run_starts() {
    // The daemon's limit is 100 bytes in total.
    let server = TestServer::start_configured(
        true,
        60,
        None,
        Arc::new(NoPower),
        100,
        DEFAULT_RUN_MAX_SEED_BYTES,
    );
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let repo = "https://example.invalid/outputs-refused.git";
    upload_bundle(&server, "upload-refused", repo, &fixture);

    let cases = [
        ("no total cap", vec![output("a.bin", 10)], None),
        (
            "total over the daemon limit",
            vec![output("a.bin", 10)],
            Some(101),
        ),
        ("parent escape", vec![output("../a.bin", 10)], Some(50)),
        ("absolute path", vec![output("/etc/hosts", 10)], Some(50)),
        ("dot part", vec![output("./a.bin", 10)], Some(50)),
        ("trailing slash", vec![output("a.bin/", 10)], Some(50)),
        (
            "duplicate path",
            vec![output("a.bin", 10), output("a.bin", 10)],
            Some(50),
        ),
    ];
    for (index, (case, outputs, total)) in cases.into_iter().enumerate() {
        let request_id = format!("refused-{index}");
        let request = shell_run(
            &request_id,
            repo,
            &fixture,
            "printf x > a.bin",
            &[],
            outputs,
            total,
        );
        let (status, body) = server.post_json("/v1/runs/start", &request);
        assert_eq!(status, 400, "{case}: {body}");
        let error: DaemonError = serde_json::from_str(&body).unwrap();
        assert_eq!(error.error, "bad_request", "{case}");
        let (status, _) = server.request("GET", &format!("/v1/runs/{request_id}/result"), None);
        assert_eq!(status, 404, "{case} must not register the run");
    }
}

#[test]
fn a_run_that_never_reaches_its_command_reports_its_outputs_missing() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let repo = "https://example.invalid/outputs-sync.git";
    upload_bundle(&server, "upload-sync", repo, &fixture);

    let mut request = shell_run(
        "run-sync",
        repo,
        &fixture,
        "printf x > a.bin",
        &[],
        vec![output("a.bin", 10)],
        Some(10),
    );
    request.expected_tree = "0".repeat(40);
    let result = run_and_wait(&server, &request);
    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Syncing,
            ..
        }
    ));
    assert_eq!(
        result.outputs,
        vec![with_status("a.bin", OutputStatus::Missing)]
    );
    assert_eq!(server.get_raw("/v1/runs/outputs/run-sync/0").0, 404);
}

#[test]
fn retained_outputs_are_pruned_with_their_log() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("hello.txt", "before\n")]);
    let repo = "https://example.invalid/outputs-prune.git";
    upload_bundle(&server, "upload-prune", repo, &fixture);

    let request = shell_run(
        "run-prune",
        repo,
        &fixture,
        "printf kept > kept.bin",
        &[],
        vec![output("kept.bin", 100)],
        Some(100),
    );
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outputs, vec![collected("kept.bin", b"kept")]);
    assert_eq!(server.get_raw("/v1/runs/outputs/run-prune/0").0, 200);
    assert!(!files_ending_with(&server.volume_mount, ".output").is_empty());

    server.clock.advance_ms(61_000);
    assert_eq!(server.get_raw("/v1/runs/outputs/run-prune/0").0, 404);
    assert_eq!(server.request("GET", &result.log.location, None).0, 404);
    assert!(
        files_ending_with(&server.volume_mount, ".output").is_empty(),
        "output bytes must go with the log"
    );
}

fn tar_entry(path: &str, typeflag: u8, mode: u32, linkname: &str, data: &[u8]) -> Vec<u8> {
    let mut header = [0_u8; 512];
    header[..path.len()].copy_from_slice(path.as_bytes());
    header[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size = if typeflag == b'0' || typeflag == b'\0' {
        data.len()
    } else {
        0
    };
    header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].fill(b' ');
    header[156] = typeflag;
    header[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

    let mut out = header.to_vec();
    if size > 0 {
        out.extend_from_slice(data);
        let rem = size % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }
    out
}

fn finish_tar(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.resize(bytes.len() + 1024, 0);
    bytes
}

#[test]
fn archive_upload_refuses_dot_dot_absolute_dotgit_and_escaping_symlinks() {
    let server = TestServer::start(true, 604_800, None);
    let repo = "https://example.invalid/bad-archive.git";
    let bad_archives = [
        (
            "parent component",
            tar_entry("../escape.txt", b'0', 0o644, "", b"bad"),
        ),
        (
            "nested parent",
            tar_entry("a/../../escape.txt", b'0', 0o644, "", b"bad"),
        ),
        (
            "absolute path",
            tar_entry("/etc/passwd", b'0', 0o644, "", b"bad"),
        ),
        (
            "dotgit path",
            tar_entry(".git/HEAD", b'0', 0o644, "", b"bad"),
        ),
        (
            "relative symlink escape",
            tar_entry("escape", b'2', 0o777, "../secret", b""),
        ),
        (
            "absolute symlink",
            tar_entry("abs", b'2', 0o777, "/etc/passwd", b""),
        ),
        ("chained symlink escape", {
            let mut tar = tar_entry("other", b'2', 0o777, "a/link/..", b"");
            tar.extend(tar_entry("a/link", b'2', 0o777, "..", b""));
            tar
        }),
    ];
    for (index, (label, payload)) in bad_archives.into_iter().enumerate() {
        let tar = finish_tar(payload);
        let (status, body) = server.post_json(
            "/v1/runs/upload",
            &RunUploadRequest::new(format!("bad-arch-{index}"), repo, None, None)
                .with_archive(Some(base64::encode(&tar))),
        );
        assert_eq!(status, 400, "{label}: {body}");
        let err: DaemonError = serde_json::from_str(&body).unwrap();
        assert_eq!(err.error, "bad_request", "{label}");
    }

    // Starting in archive mode when no archive was uploaded fails at Syncing.
    let mut start = RunStartRequest::new(
        "missing-archive",
        repo,
        "a".repeat(40),
        "b".repeat(40),
        vec!["/bin/true".to_string()],
        BTreeMap::new(),
        5_000,
        0,
        owner(),
    );
    start.source_mode = Some(RunSourceMode::Archive);
    let result = run_and_wait(&server, &start);
    assert!(matches!(
        result.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Syncing,
            ref reason,
        } if reason.contains("was not uploaded")
    ));
}

#[test]
fn oversized_seed_falls_back_to_gzip_archive_then_uses_a_known_boundary() {
    use std::os::unix::fs::PermissionsExt;

    const SEED_LIMIT: u64 = 1;
    const BLOB_BYTES: usize = 32 << 10;

    let temp = TempDir::new("barged-shallow-e2e").unwrap();
    let origin = temp.child("origin");
    let shallow = temp.child("shallow");
    let client_state = temp.child("client-state");
    fs::create_dir_all(&origin).unwrap();

    git(&origin, &["init", "--quiet", "-b", "main"]);
    git(&origin, &["config", "user.name", "Test"]);
    git(&origin, &["config", "user.email", "test@example.invalid"]);
    fs::write(origin.join("a.txt"), "v1\n").unwrap();
    git(&origin, &["add", "a.txt"]);
    git(&origin, &["commit", "-qm", "c1"]);

    fs::write(origin.join("a.txt"), "v2\n").unwrap();
    fs::write(origin.join("script.sh"), "#!/bin/sh\necho SCRIPT_OK\n").unwrap();
    fs::set_permissions(origin.join("script.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("a.txt", origin.join("link.txt")).unwrap();
    fs::write(origin.join("payload.txt"), vec![b'x'; BLOB_BYTES]).unwrap();
    git(
        &origin,
        &["add", "a.txt", "script.sh", "link.txt", "payload.txt"],
    );
    git(&origin, &["commit", "-qm", "c2"]);
    let c2 = git_out(&origin, &["rev-parse", "HEAD"]);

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
    git(&shallow, &["config", "user.name", "Test"]);
    git(&shallow, &["config", "user.email", "test@example.invalid"]);
    fs::write(shallow.join("local.txt"), "base-local\n").unwrap();
    git(&shallow, &["add", "local.txt"]);
    git(&shallow, &["commit", "-qm", "c3"]);
    let c3 = git_out(&shallow, &["rev-parse", "HEAD"]);
    fs::write(shallow.join("local.txt"), "patched-local\n").unwrap();
    fs::write(shallow.join("added.txt"), "new-file\n").unwrap();
    git(&shallow, &["add", "added.txt"]);
    let patch_path = temp.child("dirty.patch");
    let patch_out = Command::new("git")
        .arg("-C")
        .arg(&shallow)
        .args(["diff", "--binary", &c3])
        .output()
        .unwrap();
    assert!(patch_out.status.success());
    fs::write(&patch_path, &patch_out.stdout).unwrap();
    git(&shallow, &["add", "local.txt"]);
    let expected_tree = git_out(&shallow, &["write-tree"]);
    git(&shallow, &["reset", "--quiet", "HEAD", "local.txt"]);

    // Client account targeting our loopback TestServer.
    let server =
        TestServer::start_configured(true, 60, None, Arc::new(NoPower), 1 << 30, SEED_LIMIT);
    let barge = Barge::open_with(
        &client_state,
        Arc::new(FakeOs::new()),
        Arc::new(BargeClock::new(1_700_000_000_000)),
    )
    .unwrap();
    let machine = Machine::new_without_mac("test-pc", "127.0.0.1")
        .unwrap()
        .with_daemon_port(server.addr.port())
        .unwrap();
    Registry::open(&client_state).unwrap().add(machine).unwrap();
    Registry::open(&client_state)
        .unwrap()
        .pair("test-pc", &auth::hex(&TEST_RUN_CLIENT_KEY))
        .unwrap();
    fs::write(
        client_state.join("run-targets.json"),
        serde_json::json!({
            "remote": [{
                "machine": "test-pc",
                "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                "max": 1
            }]
        })
        .to_string(),
    )
    .unwrap();

    let repo = "https://example.invalid/shallow-e2e.git";
    let request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        version: Default::default(),
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: repo.to_string(),
            base: c3.clone(),
            tree: expected_tree.clone(),
            bundle: None,
            archive: None,
            patch: Some(patch_path.clone()),
        },
        command: vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!("test ! -e .git && test \"$(wc -c < payload.txt)\" -eq {BLOB_BYTES} && cat a.txt local.txt added.txt && ./script.sh && readlink link.txt"),
        ],
        cwd: None,
        env: BTreeMap::new(),
        env_place_defaults: BTreeMap::new(),
        budget: Duration::from_secs(10),
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner: RunOwner::Checkout(shallow.clone()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        submodules: None,
        secrets: Vec::new(),
    };

    let seed = seed_pack(&shallow, &c3);
    let mut metadata = seed_metadata(repo, &c3, seed.len());
    metadata.source = RunSourceEncoding::Seed {
        base: c3.clone(),
        boundaries: vec![c2.clone()],
    };
    // The advertised size is enough to refuse the body before reading the pack.
    let body = binary_body(&metadata, &seed, &[]);
    let digest = auth::hex(&Sha256::digest(&body));
    let (status, body) = request_at(
        server.addr,
        "POST",
        source_upload::PATH,
        &body[..body.len() - seed.len()],
        &[
            (source_upload::SHA256_HEADER, &digest),
            ("content-length", &body.len().to_string()),
        ],
    );

    assert_eq!(status, 413, "{body}");
    assert!(!mirror_for(&server, repo).exists());

    // 1. Empty mirror: uses archive mode, unpacks without .git, applies patch, logs notice.
    let Resolution::Remote { lease, .. } = barge.run_resolve(&request, None, &mut |_| {}).unwrap()
    else {
        panic!("expected remote resolution");
    };
    let mut events_archive = Vec::new();
    let result_archive = with_loopback_completion(server.addr, || {
        run_remote(&lease, &request, &mut |e| events_archive.push(e))
    })
    .unwrap();
    let lease_id = lease.id().to_owned();
    drop(lease);
    barge.machine_return(&lease_id).unwrap();

    assert_eq!(result_archive.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(result_archive.source_mode, Some(RunSourceMode::Archive));
    assert_eq!(result_archive.tree, expected_tree);
    assert!(!mirror_for(&server, repo).exists());
    assert!(events_archive.iter().any(|e| matches!(
        e,
        RunEvent::UploadedArchive { archive_bytes, patch_bytes }
            if *archive_bytes > 0
                && *archive_bytes < BLOB_BYTES
                && (*archive_bytes + *patch_bytes) as u64 <= source_upload::MAX_LEGACY_SOURCE_BYTES
    )));

    let log_path = result_archive
        .log
        .location
        .strip_prefix("barge://test-pc")
        .unwrap();
    let (status, body) = server.request("GET", log_path, None);
    assert_eq!(status, 200, "{body}");
    let log_doc: RunLogResponse = serde_json::from_str(&body).unwrap();
    let log_text = String::from_utf8(base64::decode(&log_doc.content_base64).unwrap()).unwrap();
    assert!(
        log_text.starts_with(
            "barge: source sent as a tree archive (shallow checkout); the work tree has no .git, so build scripts that call git will fail\n"
        ),
        "{log_text}"
    );
    assert!(
        log_text.contains("v2\npatched-local\nnew-file\nSCRIPT_OK\na.txt\n"),
        "{log_text}"
    );

    // 2. Seed mirror with boundary c2, then run the same shallow repo on the same slot:
    //    now uses a boundary bundle and restores a .git checkout.
    let seed_bundle = temp.child("seed-c2.bundle");
    git(
        &origin,
        &[
            "bundle",
            "create",
            seed_bundle.to_str().unwrap(),
            "refs/heads/main",
        ],
    );
    let seed_bytes = fs::read(&seed_bundle).unwrap();
    let (status, body) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-shallow-boundary",
            repo,
            Some(base64::encode(&seed_bytes)),
            None,
        ),
    );
    assert_eq!(status, 200, "{body}");

    let mut bundle_request = request.clone();
    bundle_request.command = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "test -d .git && git rev-parse HEAD && cat a.txt local.txt added.txt".to_string(),
    ];
    let Resolution::Remote { lease, .. } = barge
        .run_resolve(&bundle_request, None, &mut |_| {})
        .unwrap()
    else {
        panic!("expected remote resolution");
    };
    let mut events_bundle = Vec::new();
    let result_bundle = with_loopback_completion(server.addr, || {
        run_remote(&lease, &bundle_request, &mut |e| events_bundle.push(e))
    })
    .unwrap();
    let lease_id = lease.id().to_owned();
    drop(lease);
    barge.machine_return(&lease_id).unwrap();

    assert_eq!(result_bundle.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(result_bundle.source_mode, Some(RunSourceMode::Bundle));
    assert_eq!(result_bundle.tree, expected_tree);
    assert!(events_bundle
        .iter()
        .any(|e| matches!(e, RunEvent::Uploaded { .. })));
    assert!(!events_bundle
        .iter()
        .any(|e| matches!(e, RunEvent::UploadedArchive { .. })));

    let log_path = result_bundle
        .log
        .location
        .strip_prefix("barge://test-pc")
        .unwrap();
    let (status, body) = server.request("GET", log_path, None);
    assert_eq!(status, 200, "{body}");
    let log_doc: RunLogResponse = serde_json::from_str(&body).unwrap();
    let log_text = String::from_utf8(base64::decode(&log_doc.content_base64).unwrap()).unwrap();
    assert!(!log_text.contains("tree archive"), "{log_text}");
    assert!(log_text.contains(&c3), "{log_text}");
    assert!(
        log_text.contains("v2\npatched-local\nnew-file\n"),
        "{log_text}"
    );
}

#[test]
fn shallow_seed_then_boundary_bundle_and_full_clone_share_one_mirror() {
    let server = TestServer::start(true, 60, None);
    let origin = GitFixture::new(&[("a.txt", "original\n")]);
    git(&origin.dir, &["commit", "-qm", "boundary", "--allow-empty"]);
    let boundary = git_out(&origin.dir, &["rev-parse", "HEAD"]);
    let shallow = shallow_clone(&origin);
    let client_state = origin._temp.child("client");
    let barge = Barge::open_with(
        &client_state,
        Arc::new(FakeOs::new()),
        Arc::new(BargeClock::new(1_700_000_000_000)),
    )
    .unwrap();
    Registry::open(&client_state)
        .unwrap()
        .add(
            Machine::new_without_mac("test-pc", "127.0.0.1")
                .unwrap()
                .with_daemon_port(server.addr.port())
                .unwrap(),
        )
        .unwrap();
    Registry::open(&client_state)
        .unwrap()
        .pair("test-pc", &auth::hex(&TEST_RUN_CLIENT_KEY))
        .unwrap();
    fs::write(
        client_state.join("run-targets.json"),
        serde_json::json!({"remote": [{
            "machine": "test-pc",
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "max": 1
        }]})
        .to_string(),
    )
    .unwrap();

    let repo = "https://example.invalid/shallow-seed.git";
    let (status, legacy) = server.post_json(
        "/v1/runs/have",
        &RunHaveRequest::new(repo, vec![boundary.clone()]),
    );
    assert_eq!(status, 200, "{legacy}");
    let doc: RunHaveResponse = serde_json::from_str(&legacy).unwrap();
    assert_eq!(doc.max_seed_bytes, None);
    assert!(doc.have.is_empty());
    let (status, body) = server.post_json(
        "/v1/runs/have?source=1",
        &RunHaveRequest::new(repo, vec![boundary.clone()]),
    );
    assert_eq!(status, 200, "{body}");
    let doc: RunHaveResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(doc.max_seed_bytes, Some(DEFAULT_RUN_MAX_SEED_BYTES));

    let run = |checkout: &Path, patch: Option<PathBuf>, tree: String| {
        let base = git_out(checkout, &["rev-parse", "HEAD"]);
        let request = RunRequest {
            platform: PlatformConstraint::Any,
            needs: Default::default(),
            image: None,
            version: Default::default(),
            prepare: None,
            command_offline: false,
            source: RunSource { repo: repo.to_owned(), base: base.clone(), tree, bundle: None, archive: None, patch },
            command: vec![
                "/bin/sh".to_string(),
                "-ec".to_string(),
                "test -d .git; test \"$(git rev-parse HEAD)\" = \"$1\"; test \"$(git rev-parse --is-shallow-repository)\" = true; git log --oneline".to_string(),
                "sh".to_string(),
                base,
            ],
            cwd: None,
            env: BTreeMap::new(),
        env_place_defaults: BTreeMap::new(),
            budget: Duration::from_secs(10),
            fallback: Fallback::RemoteOnly,
            container_project: None,
            owner: RunOwner::Checkout(checkout.to_owned()),
            outputs: Vec::new(),
            outputs_max_bytes: None,
            submodules: None,
            secrets: Vec::new(),
        };
        let Resolution::Remote { lease, .. } =
            barge.run_resolve(&request, None, &mut |_| {}).unwrap()
        else {
            panic!("expected remote resolution");
        };
        let mut events = Vec::new();
        let result = run_remote(&lease, &request, &mut |event| events.push(event)).unwrap();
        let lease_id = lease.id().to_owned();
        drop(lease);
        barge.machine_return(&lease_id).unwrap();
        let path = result.log.location.strip_prefix("barge://test-pc").unwrap();
        let (status, log) = server.request("GET", path, None);
        assert_eq!(status, 200, "{log}");
        let log: RunLogResponse = serde_json::from_str(&log).unwrap();
        let log = String::from_utf8(base64::decode(&log.content_base64).unwrap()).unwrap();
        assert_eq!(
            result.outcome,
            RunOutcome::Exited { code: 0 },
            "{result:?}\n{log}"
        );
        assert!(!log.contains("source sent as a tree archive"));
        (result, events)
    };

    // Seed also exercises a binary patch. Verify the patch affected the
    // checked-out tree while HEAD still names the requested commit.
    fs::write(shallow.join("a.txt"), "patched\n").unwrap();
    let patch = origin._temp.child("seed.patch");
    fs::write(
        &patch,
        format!("{}\n", git_out(&shallow, &["diff", "--binary"])),
    )
    .unwrap();
    git(&shallow, &["add", "a.txt"]);
    let tree = git_out(&shallow, &["write-tree"]);
    let (seeded, events) = run(&shallow, Some(patch), tree.clone());
    assert_eq!(seeded.source_mode, Some(RunSourceMode::Seed));
    assert_eq!(seeded.base, boundary);
    assert_eq!(seeded.tree, tree);
    assert!(seeded.patch_digest.is_some());
    assert!(events.iter().any(|event| matches!(event,
        RunEvent::UploadedSeed { pack_bytes, patch_bytes } if *pack_bytes > 0 && *patch_bytes > 0
    )));

    git(&shallow, &["commit", "-qm", "local"]);
    let (incremental, events) = run(&shallow, None, git_out(&shallow, &["write-tree"]));
    assert_eq!(incremental.source_mode, Some(RunSourceMode::Bundle));
    assert!(
        events.iter().any(|event| matches!(
            event,
            RunEvent::Uploaded {
                bundle_bytes: 1..=800,
                patch_bytes: 0
            }
        )),
        "{events:?}"
    );

    // A full clone creates a sibling of the local commit. Its bundle excludes
    // the boundary that the daemon learned from the seed.
    let full_checkout = origin._temp.child("full");
    git(
        &origin.dir,
        &["clone", "--quiet", ".", full_checkout.to_str().unwrap()],
    );
    git(&full_checkout, &["config", "user.name", "Test"]);
    git(
        &full_checkout,
        &["config", "user.email", "test@example.invalid"],
    );
    git(
        &full_checkout,
        &["commit", "-qm", "full client", "--allow-empty"],
    );
    let (full, events) = run(
        &full_checkout,
        None,
        git_out(&full_checkout, &["write-tree"]),
    );
    assert_eq!(full.source_mode, Some(RunSourceMode::Bundle));
    assert!(
        events.iter().any(|event| matches!(
            event,
            RunEvent::Uploaded {
                bundle_bytes: 1..=800,
                patch_bytes: 0
            }
        )),
        "{events:?}"
    );
    let mirror = mirror_for(&server, repo);
    assert_eq!(
        git_out(&mirror, &["rev-list", &full.base]),
        format!("{}\n{boundary}", full.base)
    );
    assert_eq!(
        fs::read_to_string(mirror.join("shallow")).unwrap().trim(),
        boundary
    );
}

#[test]
fn seed_upload_replays_and_rejects_bad_packs_without_changing_the_mirror() {
    let server = TestServer::start(true, 60, None);
    let origin = GitFixture::new(&[("a.txt", "original\n")]);
    git(&origin.dir, &["commit", "-qm", "boundary", "--allow-empty"]);
    let first = shallow_clone(&origin);
    let base = git_out(&first, &["rev-parse", "HEAD"]);
    let pack = seed_pack(&first, &base);
    let repo = "https://example.invalid/replayed-seed.git";
    let mut metadata = seed_metadata(repo, &base, pack.len());
    let (status, body) = server.upload_source(&metadata, &pack, &[]);
    assert_eq!(status, 200, "{body}");
    let receipt: RunUploadResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        receipt.seed_digest.as_deref(),
        Some(format!("sha256:{}", auth::hex(&Sha256::digest(&pack))).as_str())
    );
    let (status, body) = server.upload_source(&metadata, &pack, &[]);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<RunUploadResponse>(&body).unwrap(),
        receipt
    );

    // A second cold boundary on the same repo must preserve the first boundary.
    git(&origin.dir, &["commit", "-qm", "next", "--allow-empty"]);
    let second = origin._temp.child("second-shallow");
    clone_depth_one(&origin.dir, &second);
    let later = git_out(&second, &["rev-parse", "HEAD"]);
    let next_pack = seed_pack(&second, &later);
    let mirror = mirror_for(&server, repo);
    let original_boundaries = fs::read(mirror.join("shallow")).unwrap();
    let original_refs = git_out(&mirror, &["show-ref"]);
    let packs = || {
        fs::read_dir(mirror.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let original_packs = packs();
    metadata = seed_metadata(repo, &later, next_pack.len());
    metadata.request_id = "new-boundary".into();
    let mut corrupt = next_pack.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let mut trailing = next_pack.clone();
    trailing.push(1);
    for bad in [
        &corrupt[..],
        &next_pack[..next_pack.len() - 1],
        &trailing[..],
    ] {
        metadata.source_bytes = bad.len() as u64;
        let (status, body) = server.upload_source(&metadata, bad, &[]);
        assert_eq!(status, 400, "{body}");
        assert_eq!(git_out(&mirror, &["show-ref"]), original_refs);
        assert_eq!(
            fs::read(mirror.join("shallow")).unwrap(),
            original_boundaries
        );
        assert_eq!(packs(), original_packs);
    }
    metadata.source_bytes = next_pack.len() as u64;
    let (status, body) = server.upload_source(&metadata, &next_pack, &[]);
    assert_eq!(status, 200, "{body}");
    git(&mirror, &["fsck", "--strict"]);
    let shallow = fs::read_to_string(mirror.join("shallow")).unwrap();
    assert!(shallow.lines().any(|line| line == base));
    assert!(shallow.lines().any(|line| line == later));

    let full_repo = "https://example.invalid/already-complete.git";
    let full_bundle = origin._temp.child("complete.bundle");
    git(
        &origin.dir,
        &["bundle", "create", full_bundle.to_str().unwrap(), "HEAD"],
    );
    let (status, body) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "complete-mirror",
            full_repo,
            Some(base64::encode(&fs::read(full_bundle).unwrap())),
            None,
        ),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = server.upload_source(
        &seed_metadata(full_repo, &later, next_pack.len()),
        &next_pack,
        &[],
    );
    assert_eq!(status, 200, "{body}");
    let full_mirror = mirror_for(&server, full_repo);
    assert_eq!(git_out(&full_mirror, &["rev-list", "--count", &later]), "3");
    assert!(!full_mirror.join("shallow").exists());
}

fn shallow_clone(origin: &GitFixture) -> PathBuf {
    let path = origin._temp.child("shallow");
    clone_depth_one(&origin.dir, &path);
    git(&path, &["config", "user.name", "Test"]);
    git(&path, &["config", "user.email", "test@example.invalid"]);
    path
}

fn clone_depth_one(origin: &Path, dest: &Path) {
    git(
        origin,
        &[
            "clone",
            "--quiet",
            "--depth",
            "1",
            &format!("file://{}", origin.display()),
            dest.to_str().unwrap(),
        ],
    );
}

fn seed_pack(checkout: &Path, base: &str) -> Vec<u8> {
    let mut git = Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(["pack-objects", "--stdout", "--revs"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(git.stdin.take().unwrap(), "{base}").unwrap();
    let result = git.wait_with_output().unwrap();
    assert!(result.status.success());
    result.stdout
}

fn seed_metadata(repo: &str, base: &str, bytes: usize) -> RunSourceUpload {
    RunSourceUpload {
        schema: source_upload::SCHEMA.to_owned(),
        request_id: "replay-seed".into(),
        repo: repo.to_owned(),
        source: RunSourceEncoding::Seed {
            base: base.to_owned(),
            boundaries: vec![base.to_owned()],
        },
        source_bytes: bytes as u64,
        patch_bytes: 0,
    }
}

fn mirror_for(server: &TestServer, repo: &str) -> PathBuf {
    let repo_hash = auth::hex(&Sha256::digest(repo.as_bytes())[..8]);
    server
        .volume_mount
        .join("barged/mirrors")
        .join(format!("mirror-{repo_hash}/mirror.git"))
}

fn write_executable(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
}

fn write_fake_podman(dir: &Path, body: &str) {
    write_executable(dir, "podman", body);
    // Stand-ins for the user manager, so tests never touch a real one. A unit's
    // `systemd-run` records its pid in `units/<unit>.pid` and execs the podman
    // call; `systemctl stop` terminates that pid and waits, and `is-active`
    // checks it. Every call is logged to `units.log` in `dir`.
    let state = dir.display().to_string();
    fs::create_dir_all(dir.join("units")).unwrap();
    write_executable(
        dir,
        "systemd-run",
        &SYSTEMD_RUN_FAKE.replace("__STATE__", &state),
    );
    write_executable(
        dir,
        "systemctl",
        &SYSTEMCTL_FAKE.replace("__STATE__", &state),
    );
}

const SYSTEMD_RUN_FAKE: &str = r#"#!/bin/sh
state="__STATE__"
unit=""
for arg in "$@"; do
  case "$arg" in --unit=*) unit="${arg#--unit=}" ;; esac
done
printf 'systemd-run %s\n' "$*" >> "$state/units.log"
if [ -f "$state/register-delay" ]; then sleep 1; fi
while [ "$1" != "--" ]; do
  [ "$#" -gt 0 ] || exit 2
  shift
done
shift
if [ -n "$unit" ]; then echo $$ > "$state/units/$unit.pid"; fi
# The real unit manager decodes doubled dollars before it starts Podman.
argc=$#
while [ "$argc" -gt 0 ]; do
  arg="$1"
  case "$arg" in
    *'$$'*) arg=$(printf '%s.' "$arg" | sed 's/[$][$]/$/g'); arg=${arg%.} ;;
  esac
  shift
  set -- "$@" "$arg"
  argc=$((argc-1))
done
exec "$@"
"#;

const SYSTEMCTL_FAKE: &str = r#"#!/bin/sh
state="__STATE__"
printf 'systemctl %s\n' "$*" >> "$state/units.log"
alive() { kill -0 "$1" 2>/dev/null && [ "$(ps -o stat= -p "$1" 2>/dev/null | cut -c1)" != "Z" ]; }
for last; do :; done
case "$2" in
  list-units) exit 0 ;;
  stop)
    pidfile="$state/units/$last.pid"
    if [ -f "$pidfile" ]; then
      pid=$(cat "$pidfile")
      kill -TERM "$pid" 2>/dev/null
      i=0
      while alive "$pid" && [ "$i" -lt 400 ]; do
        sleep 0.05
        i=$((i + 1))
      done
    fi
    exit 0
    ;;
  is-active)
    pidfile="$state/units/$last.pid"
    if [ -f "$pidfile" ] && alive "$(cat "$pidfile")"; then exit 0; fi
    exit 3
    ;;
esac
exit 0
"#;

fn open_run_stream(addr: SocketAddr, path: &str) -> (u16, BufReader<TcpStream>) {
    let mut stream = TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    if status == 200 {
        loop {
            line.clear();
            assert_ne!(
                reader.read_line(&mut line).unwrap(),
                0,
                "incomplete stream headers"
            );
            if line == "\r\n" {
                break;
            }
        }
    }
    (status, reader)
}

fn read_stream_event(reader: &mut BufReader<TcpStream>) -> Option<RunStreamEvent> {
    let mut size = String::new();
    assert_ne!(
        reader.read_line(&mut size).unwrap(),
        0,
        "incomplete run stream"
    );
    let size = usize::from_str_radix(size.trim(), 16).unwrap();
    if size == 0 {
        return None;
    }
    let mut chunk = vec![0; size];
    reader.read_exact(&mut chunk).unwrap();
    let mut crlf = [0; 2];
    reader.read_exact(&mut crlf).unwrap();
    assert_eq!(&crlf, b"\r\n");
    Some(serde_json::from_slice(&chunk).unwrap())
}

/// Keep the stream open after the expected event so dropping it does not
/// cancel the live run while the test is still exercising it.
fn wait_for_stream_event(
    addr: SocketAddr,
    request_id: &str,
    mut matches: impl FnMut(&RunStreamEventKind) -> bool,
) -> BufReader<TcpStream> {
    let (status, mut reader) = open_run_stream(addr, &format!("/v1/runs/{request_id}/stream"));
    assert_eq!(status, 200, "cannot attach to run {request_id:?}");
    while let Some(event) = read_stream_event(&mut reader) {
        if matches(&event.event) {
            return reader;
        }
        if let RunStreamEventKind::Finished { result } = event.event {
            panic!(
                "run {request_id:?} finished before expected stream event: {:?}",
                result.outcome
            );
        }
    }
    panic!("stream for run {request_id:?} closed before expected event");
}

fn wait_for_stream_output(
    addr: SocketAddr,
    request_id: &str,
    needle: &str,
) -> BufReader<TcpStream> {
    wait_for_stream_event(addr, request_id, |kind| {
        let RunStreamEventKind::Output { data_base64, .. } = kind else {
            return false;
        };
        base64::decode(data_base64)
            .is_some_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
    })
}

#[test]
fn remote_run_with_podman_image_reports_state_result_and_argv() {
    const DEFAULT_IMAGE: &str = "localhost/barge-run:fedora45";
    const CUSTOM_IMAGE: &str = "localhost/barge-run:custom";
    let env_dir = TempDir::new("barged-fake-podman").unwrap();
    let bin_dir = env_dir.child("bin");
    let home_dir = env_dir.child("home");
    let cargo_dir = home_dir.join(".cargo");
    let cargo_bin = cargo_dir.join("bin");
    let cargo_registry = cargo_dir.join("registry");
    let cargo_git = cargo_dir.join("git");
    let rustup_dir = home_dir.join(".rustup");
    let config_dir = home_dir.join(".config/barged");
    let argv_log = env_dir.child("podman-argv.log");
    for d in [
        &bin_dir,
        &cargo_bin,
        &cargo_registry,
        &cargo_git,
        &rustup_dir,
        &config_dir,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(config_dir.join("clients.json"), "{}").unwrap();
    fs::write(cargo_dir.join("config.toml"), "[net]\nretry = 2\n").unwrap();
    fs::write(
        cargo_dir.join("credentials.toml"),
        "[registry]\ntoken = \"secret\"\n",
    )
    .unwrap();
    fs::write(
        cargo_dir.join("credentials"),
        "[registry]\ntoken = \"legacy\"\n",
    )
    .unwrap();

    // Fake podman validates the image, verifies `--entrypoint=` is cleared,
    // records `podman run` argv, maps `/.barge-exec` to the bind-mounted
    // `barged` binary, loads the private env file, and executes the command
    // inside `--workdir`.
    write_fake_podman(
        &bin_dir,
        &format!(
            r#"#!/bin/sh
case "$1" in
  image)
    if [ "$2" = "exists" ] && {{ [ "$3" = "{default_image}" ] || [ "$3" = "{custom_image}" ]; }}; then
      exit 0
    fi
    if [ "$2" = "inspect" ]; then
      echo "sha256:feedface01234567"
      exit 0
    fi
    exit 1
    ;;
  run)
    for arg in "$@"; do
      printf '%s\n' "$arg" >> "{log}"
    done
    shift
    workdir=""
    helper=""
    status_host=""
    cname=""
    saw_entrypoint=0
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --entrypoint=) saw_entrypoint=1; shift ;;
        --rm|--init|--userns=*|--network=*|--security-opt=*|--label=*|--pull=never|--timeout=*|--interactive) shift ;;
        --name) cname="$2"; shift 2 ;;
        --tmpfs) shift 2 ;;
        --volume)
          case "$2" in
            *:/.barge-exec:ro) helper="${{2%:/.barge-exec:ro}}" ;;
            *:/.barge-status) status_host="${{2%:/.barge-status}}" ;;
          esac
          shift 2
          ;;
        --env-file)
          while IFS= read -r entry; do export "$entry"; done < "$2"
          shift 2
          ;;
        --workdir) workdir="$2"; shift 2 ;;
        *) break ;;
      esac
    done
    if [ "$saw_entrypoint" != "1" ]; then
      echo "image ENTRYPOINT was not cleared" >&2
      exit 98
    fi
    if [ -n "$cname" ]; then
      echo "$$" > "{pid_dir}/$cname.pid"
    fi
    # $1 is the image reference; remaining args are `/.barge-exec __exec-wait /.barge-status -- ...`.
    shift
    if [ "$1" = "/.barge-exec" ] && [ -n "$helper" ]; then
      shift
      sub="$1"
      shift
      st="$1"
      shift
      if [ "$st" = "/.barge-status" ] && [ -n "$status_host" ]; then
        st="$status_host"
      fi
      cd "$workdir"
      exec "$helper" "$sub" "$st" "$@"
    fi
    cd "$workdir"
    exec "$@"
    ;;
  stop)
    # Forward SIGTERM to the running helper PID (simulating catatonit) and wait briefly.
    shift
    while [ "$#" -gt 1 ]; do shift; done
    pid_file="{pid_dir}/$1.pid"
    if [ -f "$pid_file" ]; then
      pid=$(cat "$pid_file")
      kill -TERM "$pid" 2>/dev/null || true
      i=0
      while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 40 ]; do
        sleep 0.05
        i=$((i + 1))
      done
    fi
    exit 0
    ;;
  ps) exit 0 ;;
  kill|rm)
    exit 0
    ;;
esac
exit 1
"#,
            log = argv_log.display(),
            pid_dir = bin_dir.display(),
            default_image = DEFAULT_IMAGE,
            custom_image = CUSTOM_IMAGE
        ),
    );

    let host_env = HostEnv {
        home: home_dir.clone(),
        path: format!("{}:/usr/bin:/bin", bin_dir.display()),
        user: "tester".to_string(),
        transient_units: true,
    };
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            volume: Some("Builds".into()),
            log_retention_s: 3600,
            image: Some(DEFAULT_IMAGE.into()),
            images: BTreeMap::from([
                ("playwright".into(), DEFAULT_IMAGE.into()),
                ("custom".into(), CUSTOM_IMAGE.into()),
            ]),
            ..RunsConfig::default()
        },
        Some(host_env),
        Arc::new(NoPower),
        None,
    );

    // Plain /v1/state omits run_image to stay compatible with older clients.
    let (status, plain_body) = server.request("GET", "/v1/state", None);
    assert_eq!(status, 200);
    let plain_json: serde_json::Value = serde_json::from_str(&plain_body).unwrap();
    assert!(
        plain_json.get("run_image").is_none(),
        "plain /v1/state must omit run_image: {plain_body}"
    );
    assert!(plain_json.get("run_images").is_none(), "{plain_body}");
    let plain_state: barge_machine::State = serde_json::from_value(plain_json.clone()).unwrap();
    assert!(plain_state.run_images.is_empty());
    assert_eq!(serde_json::to_value(plain_state).unwrap(), plain_json);

    let (status, body) = server.request("GET", "/v1/state?runs=1", None);
    assert_eq!(status, 200, "{body}");
    let state: barge_machine::State = serde_json::from_str(&body).unwrap();
    assert!(state.run_capabilities.iter().any(|cap| cap == "images"));
    assert_eq!(state.run_images, ["custom", "playwright"]);
    assert!(!body.contains(CUSTOM_IMAGE), "{body}");

    // /v1/state?load=1 and /v1/state?image=1 both report run_image with its ID.
    for query in ["/v1/state?load=1", "/v1/state?image=1"] {
        let (status, body) = server.request("GET", query, None);
        assert_eq!(status, 200);
        let state: barge_machine::State = serde_json::from_str(&body).unwrap();
        let img = state.run_image.expect("run_image present on opt-in state");
        assert_eq!(img.reference, DEFAULT_IMAGE);
        assert_eq!(img.id.as_deref(), Some("sha256:feedface01234567"));
    }

    let fixture = GitFixture::new(&[("README.md", "hello\n")]);
    let repo = "https://example.invalid/podman-repo.git";
    let upload_req = RunUploadRequest::new(
        "podman-run-1",
        repo,
        Some(base64::encode(&fixture.bundle)),
        None,
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/upload",
        Some(&serde_json::to_vec(&upload_req).unwrap()),
    );
    assert_eq!(status, 200);

    let mut env = BTreeMap::new();
    env.insert("CUSTOM_FLAG".to_string(), "yes".to_string());
    env.insert("RUSTUP_TOOLCHAIN".to_string(), "1.97.1".to_string());
    let start_req = RunStartRequest::new(
        "podman-run-1",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            r#"printf 'in-image:%s:%s' "$RUSTUP_TOOLCHAIN" "$CUSTOM_FLAG""#.to_string(),
        ],
        env,
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    let legacy_json = serde_json::to_value(&start_req).unwrap();
    assert!(legacy_json.get("image").is_none());
    let legacy_request: RunStartRequest = serde_json::from_value(legacy_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&legacy_request).unwrap(), legacy_json);
    let result = run_and_wait(&server, &legacy_request);
    let (status, log_body) = server.request("GET", &result.log.location, None);
    assert_eq!(status, 200);
    let log_doc: RunLogResponse = serde_json::from_str(&log_body).unwrap();
    let log_text = String::from_utf8(base64::decode(&log_doc.content_base64).unwrap()).unwrap();
    assert_eq!(
        result.outcome,
        RunOutcome::Exited { code: 0 },
        "log:\n{log_text}"
    );
    assert_eq!(result.image.as_deref(), Some(DEFAULT_IMAGE));
    assert!(
        log_text.contains("in-image:1.97.1:yes"),
        "environment values must reach the container command unchanged: {log_text:?}"
    );

    let recorded = fs::read_to_string(&argv_log).unwrap();
    let lines: Vec<&str> = recorded.lines().collect();
    assert!(lines.contains(&"--rm"), "{recorded}");
    assert!(lines.contains(&"--init"), "{recorded}");
    assert!(lines.contains(&"--userns=keep-id"), "{recorded}");
    assert!(lines.contains(&"--network=host"), "{recorded}");
    assert!(
        lines.contains(&"--security-opt=label=disable"),
        "{recorded}"
    );
    assert!(lines.contains(&"--entrypoint="), "{recorded}");
    assert!(lines.contains(&"barge-run-cmd-podman-run-1"), "{recorded}");
    {
        let units = fs::read_to_string(bin_dir.join("units.log")).unwrap();
        assert!(
            units.contains("--unit=barge-run-cmd-podman-run-1")
                && units.contains("--property=KillMode=mixed")
                && !units.contains("ProtectSystem"),
            "run must go through its own sandbox-free transient unit: {units}"
        );
    }
    assert!(lines.contains(&"/.barge-exec"), "{recorded}");
    assert!(lines.contains(&"__exec-wait"), "{recorded}");
    assert!(lines.contains(&"/.barge-status"), "{recorded}");
    assert!(lines.contains(&"--env-file"), "{recorded}");
    assert!(lines.contains(&"--pull=never"), "{recorded}");
    assert!(lines.contains(&DEFAULT_IMAGE), "{recorded}");
    assert!(!lines.contains(&CUSTOM_IMAGE), "{recorded}");
    assert!(!recorded.contains("CUSTOM_FLAG=yes"), "{recorded}");
    assert!(!recorded.contains("RUSTUP_TOOLCHAIN=1.97.1"), "{recorded}");
    assert!(
        lines
            .iter()
            .any(|l| { l.ends_with(&format!("/cargo-home/shared:{}", cargo_dir.display())) }),
        "expected volume-wide shared Barge Cargo-home mount: {recorded}"
    );
    for tool in [&cargo_bin, &cargo_dir.join("config.toml"), &rustup_dir] {
        assert!(
            lines.contains(&format!("{}:{}:ro", tool.display(), tool.display()).as_str()),
            "expected read-only tool mount for {}: {recorded}",
            tool.display()
        );
    }
    assert!(
        lines.iter().any(|l| *l
            == format!(
                "{}:{}",
                cargo_dir.join(".package-cache").display(),
                cargo_dir.join(".package-cache").display()
            )),
        "expected ~/.cargo/.package-cache bind mount: {recorded}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("credentials")
            || *l == format!("{}:{}", cargo_dir.display(), cargo_dir.display())),
        "host ~/.cargo directory itself and credentials* must never be mounted: {recorded}"
    );
    assert!(
        !lines.iter().any(|l| l.contains(".config/barged")),
        "barged config dir must never be mounted: {recorded}"
    );

    let multiline = RunStartRequest::new(
        "podman-multiline-env",
        repo,
        &fixture.head,
        &fixture.tree,
        [
            "/bin/sh",
            "-c",
            r#"if IFS= read -r unused; then exit 20; fi; printf '%s' "$MULTILINE""#,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        BTreeMap::from([("MULTILINE".to_string(), "first\nsecond\r".to_string())]),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    let result = run_and_wait(&server, &multiline);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
    let (status, log_body) = server.request("GET", &result.log.location, None);
    assert_eq!(status, 200);
    let log: RunLogResponse = serde_json::from_str(&log_body).unwrap();
    let output = String::from_utf8(base64::decode(&log.content_base64).unwrap()).unwrap();
    assert!(output.contains("first\nsecond\r"));
    assert!(!fs::read_to_string(&argv_log)
        .unwrap()
        .contains("first\nsecond"));

    // Direct binary execution with no shell or Python wrapper (shell-less image path).
    let mut direct_req = RunStartRequest::new(
        "podman-direct-bin",
        repo,
        &fixture.head,
        &fixture.tree,
        vec!["/usr/bin/true".to_string()],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    for name in ["unknown", CUSTOM_IMAGE] {
        direct_req.image = Some(name.into());
        let (status, body) = server.post_json("/v1/runs/start", &direct_req);
        assert_eq!(status, 409, "{body}");
        let error: DaemonError = serde_json::from_str(&body).unwrap();
        assert_eq!(error.error, "refused");
        assert!(error.message.contains(name), "{error:?}");
    }
    fs::write(&argv_log, "").unwrap();
    direct_req.image = Some("custom".into());
    let result = run_and_wait(&server, &direct_req);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(result.image.as_deref(), Some(CUSTOM_IMAGE));
    let argv = fs::read_to_string(&argv_log).unwrap();
    assert!(argv.lines().any(|arg| arg == CUSTOM_IMAGE), "{argv}");
    assert!(!argv.lines().any(|arg| arg == DEFAULT_IMAGE), "{argv}");

    // New top-level Cargo-home files persist to the host and are visible in a
    // subsequent run alongside host config.toml.
    let cargo_write_req = RunStartRequest::new(
        "podman-cargo-write",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo persisted > \"$HOME/.cargo/new-top-level.txt\" && grep -q 'retry = 2' \"$HOME/.cargo/config.toml\"".to_string(),
        ],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &cargo_write_req).outcome,
        RunOutcome::Exited { code: 0 }
    );
    assert_eq!(
        fs::read_to_string(cargo_dir.join("new-top-level.txt"))
            .unwrap()
            .trim(),
        "persisted"
    );
    let cargo_read_req = RunStartRequest::new(
        "podman-cargo-read",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "grep -q persisted \"$HOME/.cargo/new-top-level.txt\"".to_string(),
        ],
        BTreeMap::new(),
        15_000,
        1,
        RunOwner::Worktree("wt-podman-slot1".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &cargo_read_req).outcome,
        RunOutcome::Exited { code: 0 }
    );
    let recorded_after_slot1 = fs::read_to_string(&argv_log).unwrap();
    let shared_cargo_mounts: std::collections::BTreeSet<&str> = recorded_after_slot1
        .lines()
        .filter(|l| l.ends_with(&format!("/cargo-home/shared:{}", cargo_dir.display())))
        .collect();
    assert_eq!(
        shared_cargo_mounts.len(),
        1,
        "all slots must mount the single volume-wide shared cargo home: {shared_cargo_mounts:?}"
    );

    // Concurrent lock exclusion across slots + host: start slot 0 before host
    // `.package-cache` exists, touch `.package-cache` on the host while slot 0
    // holds an exclusive flock, and confirm slot 1 cannot acquire a separate lock.
    let _ = fs::remove_file(cargo_dir.join(".package-cache"));
    let lock_release_gate = cargo_dir.join("registry/lock-release-gate");
    let slot0_lock_req = RunStartRequest::new(
        "podman-lock-slot0",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "python3".to_string(),
            "-c".to_string(),
            format!(
                "import fcntl, os, time\np = os.path.join(os.environ['HOME'], '.cargo', '.package-cache')\nf = open(p, 'a+b')\nfcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\nprint('lock-held', flush=True)\nwhile not os.path.exists({gate:?}):\n    time.sleep(0.05)\n",
                gate = lock_release_gate.to_string_lossy()
            ),
        ],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-lock-0".to_string()),
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&slot0_lock_req).unwrap()),
    );
    assert_eq!(status, 202);
    let _lock_stream = wait_for_stream_output(server.addr, "podman-lock-slot0", "lock-held");

    // Simulate a host Cargo process opening/creating `.package-cache` while slot 0 holds it.
    let host_lock_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cargo_dir.join(".package-cache"))
        .unwrap();
    drop(host_lock_file);

    // Slot 1 must observe slot 0's lock on the exact same inode and fail LOCK_NB.
    let slot1_lock_req = RunStartRequest::new(
        "podman-lock-slot1",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "python3".to_string(),
            "-c".to_string(),
            "import fcntl, os, sys\np = os.path.join(os.environ['HOME'], '.cargo', '.package-cache')\nf = open(p, 'a+b')\ntry:\n    fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\n    sys.exit(1)\nexcept BlockingIOError:\n    sys.exit(0)\n"
                .to_string(),
        ],
        BTreeMap::new(),
        15_000,
        1,
        RunOwner::Worktree("wt-lock-1".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &slot1_lock_req).outcome,
        RunOutcome::Exited { code: 0 }
    );
    fs::write(&lock_release_gate, b"release").unwrap();
    assert_eq!(
        server.wait_for_result("podman-lock-slot0").outcome,
        RunOutcome::Exited { code: 0 }
    );

    // Cancelling a running containerized command forwards SIGTERM through
    // `/.barge-exec` so the command's SIGTERM cleanup handler runs.
    let trap_marker = cargo_dir.join("cancel-sigterm-seen.txt");
    let cancel_sigterm_req = RunStartRequest::new(
        "podman-cancel-sigterm",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!(
                "trap 'echo got-sigterm > \"{}\"; exit 0' TERM; echo cancel-ready; while true; do sleep 0.05; done",
                trap_marker.display()
            ),
        ],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&cancel_sigterm_req).unwrap()),
    );
    assert_eq!(status, 202);
    let _cancel_sig_stream =
        wait_for_stream_output(server.addr, "podman-cancel-sigterm", "cancel-ready");
    let cancel_body = serde_json::to_vec(&RunCancelRequest::default()).unwrap();
    let (status, _) = server.request(
        "POST",
        "/v1/runs/podman-cancel-sigterm/cancel",
        Some(&cancel_body),
    );
    assert_eq!(status, 200);
    assert_eq!(
        server.wait_for_result("podman-cancel-sigterm").outcome,
        RunOutcome::Cancelled
    );
    assert_eq!(
        fs::read_to_string(&trap_marker).unwrap().trim(),
        "got-sigterm"
    );

    // Removing $TMPDIR or unlinking the host status path while running must not
    // invalidate exit status reporting (parent reads from its pre-opened handle).
    let unlink_status_req = RunStartRequest::new(
        "podman-unlink-status",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "rm -f \"$(dirname \"$TMPDIR\")/.barge-status/barge-run-cmd-podman-unlink-status\" && rmdir \"$TMPDIR\" && exit 143".to_string(),
        ],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &unlink_status_req).outcome,
        RunOutcome::Exited { code: 143 }
    );

    // Explicit exit 143 stays Exited { code: 143 }, whereas SIGTERM is Signalled { signal: 15 }.
    let exit_143_req = RunStartRequest::new(
        "podman-exit-143",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 143".to_string(),
        ],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &exit_143_req).outcome,
        RunOutcome::Exited { code: 143 }
    );

    let sigterm_req = RunStartRequest::new(
        "podman-sigterm",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "kill -TERM $$".to_string(),
        ],
        BTreeMap::new(),
        15_000,
        0,
        RunOwner::Worktree("wt-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &sigterm_req).outcome,
        RunOutcome::Signalled { signal: 15 }
    );
}

#[test]
fn concurrent_colliding_request_ids_use_distinct_containers_and_cancel_independently() {
    let env_dir = TempDir::new("barged-podman-collide").unwrap();
    let bin_dir = env_dir.child("bin");
    let home_dir = env_dir.child("home");
    let foo_started = env_dir.child("foo-tc-started");
    assert!(Command::new("mkfifo")
        .arg(&foo_started)
        .status()
        .unwrap()
        .success());
    let release_other = env_dir.child("release-other");
    let stop_log = env_dir.child("stop.log");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();

    // Fake podman distinguishes containers by `--name`: `barge-run-tc-foo`
    // blocks until cancelled while `barge-run-cmd-foo-toolchain` emits a ready
    // line on stdout, waits for `release_other`, and exits 0.
    write_fake_podman(
        &bin_dir,
        &format!(
            r#"#!/bin/sh
case "$1" in
  image)
    if [ "$2" = "exists" ]; then exit 0; fi
    if [ "$2" = "inspect" ]; then echo "sha256:1234"; exit 0; fi
    exit 1
    ;;
  run)
    shift
    cname=""
    status_host=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --entrypoint=|--rm|--init|--userns=*|--network=*|--security-opt=*|--label=*|--pull=never|--timeout=*|--interactive) shift ;;
        --volume)
          case "$2" in
            *:/.barge-status) status_host="${{2%:/.barge-status}}" ;;
          esac
          shift 2
          ;;
        --env-file|--workdir|--tmpfs) shift 2 ;;
        --name) cname="$2"; shift 2 ;;
        *) break ;;
      esac
    done
    if [ "$cname" = "barge-run-tc-foo" ]; then
      echo started > "{foo_started}"
      {WAIT_FOR_STOP}
    fi
    if [ "$cname" = "barge-run-cmd-foo-toolchain" ]; then
      echo "ready-cmd-other"
      while [ ! -f "{release_other}" ]; do
        sleep 0.05
      done
      if [ -n "$status_host" ]; then echo "exit 0" > "$status_host"; fi
      exit 0
    fi
    if [ -n "$status_host" ]; then echo "exit 0" > "$status_host"; fi
    exit 0
    ;;
  ps) exit 0 ;;
  stop|kill|rm)
    printf '%s\n' "$*" >> "{stop_log}"
    exit 0
    ;;
esac
exit 1
"#,
            foo_started = foo_started.display(),
            release_other = release_other.display(),
            stop_log = stop_log.display(),
        ),
    );

    let host_env = HostEnv {
        home: home_dir,
        path: format!("{}:/usr/bin:/bin", bin_dir.display()),
        user: "tester".to_string(),
        transient_units: true,
    };
    let server = TestServer::start_with_image(
        true,
        3600,
        Some(host_env),
        Arc::new(NoPower),
        1 << 30,
        DEFAULT_RUN_MAX_SEED_BYTES,
        Some("localhost/barge-run:fedora45".to_string()),
    );

    // Repo with rust-toolchain.toml so `foo` enters the toolchain probe
    // (`barge-run-tc-foo`) while `foo-toolchain` runs its command
    // (`barge-run-cmd-foo-toolchain`) in slot 1.
    let fixture = GitFixture::new(&[(
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"1.100.0\"\n",
    )]);
    let repo = "https://example.invalid/collide-repo.git";
    let upload_req =
        RunUploadRequest::new("foo", repo, Some(base64::encode(&fixture.bundle)), None);
    let (status, _) = server.request(
        "POST",
        "/v1/runs/upload",
        Some(&serde_json::to_vec(&upload_req).unwrap()),
    );
    assert_eq!(status, 200);

    let foo_req = RunStartRequest::new(
        "foo",
        repo,
        &fixture.head,
        &fixture.tree,
        vec!["/bin/true".to_string()],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-foo".to_string()),
    );
    let other_req = RunStartRequest::new(
        "foo-toolchain",
        repo,
        &fixture.head,
        &fixture.tree,
        vec!["/bin/true".to_string()],
        BTreeMap::new(),
        30_000,
        1,
        RunOwner::Worktree("wt-other".to_string()),
    );
    let (s1, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&foo_req).unwrap()),
    );
    assert_eq!(s1, 202);
    let (s2, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&other_req).unwrap()),
    );
    assert_eq!(s2, 202);

    // Synchronize on explicit stream events so slow Git preparation under host
    // contention cannot cause spurious timeouts. Keep both streams open until
    // each run finishes so closing a stream does not trigger disconnect-cancel.
    let _foo_stream = wait_for_stream_event(server.addr, "foo", |kind| {
        matches!(
            kind,
            RunStreamEventKind::Stage {
                stage: RunStage::Toolchain
            }
        )
    });
    assert_eq!(fs::read_to_string(&foo_started).unwrap(), "started\n");
    let _other_stream = wait_for_stream_output(server.addr, "foo-toolchain", "ready-cmd-other");

    // Cancel `foo`; `foo-toolchain` must stay unaffected and complete cleanly.
    let cancel_body = serde_json::to_vec(&RunCancelRequest::default()).unwrap();
    let (status, _) = server.request("POST", "/v1/runs/foo/cancel", Some(&cancel_body));
    assert_eq!(status, 200);
    assert_eq!(server.wait_for_result("foo").outcome, RunOutcome::Cancelled);

    fs::write(&release_other, b"go").unwrap();
    assert_eq!(
        server.wait_for_result("foo-toolchain").outcome,
        RunOutcome::Exited { code: 0 }
    );

    let stops = fs::read_to_string(&stop_log).unwrap_or_default();
    assert!(
        stops.contains("barge-run-tc-foo"),
        "expected stop for barge-run-tc-foo: {stops:?}"
    );
    assert!(
        !stops.contains("barge-run-cmd-foo-toolchain"),
        "cancelling foo must never stop foo-toolchain: {stops:?}"
    );
}

#[test]
fn daemon_shutdown_cancels_active_podman_run_and_stops_container() {
    let env_dir = TempDir::new("barged-podman-shutdown").unwrap();
    let bin_dir = env_dir.child("bin");
    let home_dir = env_dir.child("home");
    let stop_log = env_dir.child("stop.log");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();

    write_fake_podman(
        &bin_dir,
        &format!(
            r#"#!/bin/sh
case "$1" in
  image)
    if [ "$2" = "exists" ]; then exit 0; fi
    if [ "$2" = "inspect" ]; then echo "sha256:aaaabbbb"; exit 0; fi
    exit 1
    ;;
  run)
    echo "ready-shutdown"
    {WAIT_FOR_STOP}
    ;;
  stop)
    printf '%s\n' "$*" >> "{stop_log}"
    exit 0
    ;;
  ps) exit 0 ;;
  kill|rm)
    printf '%s\n' "$*" >> "{stop_log}"
    exit 0
    ;;
esac
exit 1
"#,
            stop_log = stop_log.display(),
        ),
    );

    let host_env = HostEnv {
        home: home_dir,
        path: format!("{}:/usr/bin:/bin", bin_dir.display()),
        user: "tester".to_string(),
        transient_units: true,
    };
    let mut server = TestServer::start_with_image(
        true,
        3600,
        Some(host_env),
        Arc::new(NoPower),
        1 << 30,
        DEFAULT_RUN_MAX_SEED_BYTES,
        Some("localhost/barge-run:fedora45".to_string()),
    );

    let fixture = GitFixture::new(&[("README.md", "hello\n")]);
    let repo = "https://example.invalid/shutdown-repo.git";
    let upload_req = RunUploadRequest::new(
        "shutdown-run-1",
        repo,
        Some(base64::encode(&fixture.bundle)),
        None,
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/upload",
        Some(&serde_json::to_vec(&upload_req).unwrap()),
    );
    assert_eq!(status, 200);

    let start_req = RunStartRequest::new(
        "shutdown-run-1",
        repo,
        &fixture.head,
        &fixture.tree,
        vec!["sleep".to_string(), "30".to_string()],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-shutdown".to_string()),
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&start_req).unwrap()),
    );
    assert_eq!(status, 202);

    let _shutdown_stream = wait_for_stream_output(server.addr, "shutdown-run-1", "ready-shutdown");

    // Shut down the daemon and wait for serve_all to return.
    server.running.store(false, Ordering::SeqCst);
    server.handle.take().unwrap().join().unwrap();

    let stops = fs::read_to_string(&stop_log).unwrap_or_default();
    assert!(
        stops.contains("stop --time 2 barge-run-cmd-shutdown-run-1"),
        "daemon shutdown must stop active container by name: {stops:?}"
    );
}

fn podman_output(home: Option<&Path>, args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut command = Command::new("podman");
    command.args(args);
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command.output()
}

/// Whether `stderr` shows rootless Podman cannot create containers here:
/// the `newuidmap`/`newgidmap` helpers or unprivileged user namespaces are
/// unavailable. Inside a native run this process inherits barged's systemd
/// sandbox (a private mount namespace and seccomp filters from properties
/// the runs drop-in does not reset), so rootless Podman cannot create its
/// pause user namespace even though barged's own calls escape the sandbox
/// in transient units. Podman reports this as `newuidmap: write to uid_map
/// failed`, `newuidmap: Could not set caps`, or a failed user-namespace
/// creation. That environment cannot exercise real container runs at all,
/// so skip instead of failing operationally.
fn rootless_unavailable(stderr: &str) -> bool {
    let stderr = stderr.to_lowercase();
    stderr.contains("newuidmap")
        || stderr.contains("uid_map")
        || stderr.contains("user namespace")
        || stderr.contains("could not set caps")
}

/// Skip reason when `stderr` shows rootless container creation is
/// unavailable, naming the missing capability and how to provide it.
fn rootless_skip_reason(stderr: &str) -> Option<String> {
    if !rootless_unavailable(stderr) {
        return None;
    }
    let detail = stderr.trim();
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    Some(format!(
        "rootless podman cannot run containers in this environment{detail}; \
         install the uidmap helpers (`newuidmap`/`newgidmap`) and allow \
         unprivileged user namespaces"
    ))
}

/// Why the real-Podman test cannot run on this host, or `None` when the
/// local image is present and rootless container execution works. Podman
/// exits `1` when the image is absent and `125` when it cannot access
/// local storage or find the image, so both are skips here: this is an
/// opportunistic integration test, and an unrelated red run helps no
/// reviewer. `podman image exists` alone is not enough — it can succeed
/// where rootless container creation cannot — so a trivial container run
/// probes execution before the integration flow. Failures the probe does
/// not attribute to a missing capability still panic.
fn real_podman_skip_reason(image: &str, home: Option<&Path>) -> Option<String> {
    const MISSING_BINARY: &str = "the podman binary is not installed; install \
         Podman and ensure `podman` is on `PATH`";
    match podman_output(home, &["image", "exists", image]) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Some(MISSING_BINARY.to_string());
        }
        Err(err) => {
            panic!("failed to execute podman image exists {image:?}: {err}");
        }
        Ok(out) if out.status.success() => {}
        Ok(out) if out.status.code() == Some(1) => {
            return Some(format!(
                "local podman image {image:?} is not present; build it with \
                 `podman build -t {image} packaging/barged/run-image` or set \
                 BARGE_TEST_PODMAN_IMAGE to a local image"
            ));
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if let Some(reason) = rootless_skip_reason(&stderr) {
                return Some(reason);
            }
            if out.status.code() == Some(125) {
                let detail = stderr.trim();
                let detail = if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                };
                return Some(format!(
                    "podman exited 125 checking local image {image:?} (missing \
                     image or inaccessible local storage){detail}; build it with \
                     `podman build -t {image} packaging/barged/run-image` or set \
                     BARGE_TEST_PODMAN_IMAGE to a local image"
                ));
            }
            panic!(
                "podman image exists {image:?} failed operationally (status={}):\nstdout: {}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                stderr,
            );
        }
    }

    match podman_output(
        home,
        &[
            "run",
            "--rm",
            "--pull=never",
            "--network=none",
            "--entrypoint",
            "/bin/sh",
            image,
            "-c",
            "true",
        ],
    ) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(MISSING_BINARY.to_string()),
        Err(err) => {
            panic!("failed to execute podman run probe for image {image:?}: {err}");
        }
        Ok(out) if out.status.success() => None,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if let Some(reason) = rootless_skip_reason(&stderr) {
                return Some(reason);
            }
            panic!(
                "podman rootless probe failed operationally (status={}):\nstdout: {}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                stderr,
            );
        }
    }
}

#[test]
fn real_podman_run_and_cancel_leaves_no_container_behind() {
    let image = std::env::var("BARGE_TEST_PODMAN_IMAGE")
        .unwrap_or_else(|_| "localhost/barge-run:fedora45".to_string());
    if let Some(reason) = real_podman_skip_reason(&image, None) {
        eprintln!("skipping real podman test: {reason}");
        return;
    }

    // Use a dedicated temporary HOME so we can test concurrent atomic
    // credential replacement without touching the operator's real `~/.cargo`,
    // while symlinking Podman's storage and config dirs from the real HOME so
    // rootless Podman uses the exact same image store as the precheck above.
    let home_dir = TempDir::new("barged-real-podman-home").unwrap();
    let cargo_home = home_dir.child(".cargo");
    fs::create_dir_all(&cargo_home).unwrap();
    fs::write(cargo_home.join("config.toml"), "[net]\nretry = 2\n").unwrap();
    let real_host = HostEnv::from_process();
    for rel in [".local/share/containers", ".config/containers"] {
        let real_path = real_host.home.join(rel);
        if real_path.exists() {
            let link_path = home_dir.child(rel);
            if let Some(parent) = link_path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            std::os::unix::fs::symlink(&real_path, &link_path).unwrap();
        }
    }
    // Re-check under the dedicated HOME: the storage symlinks above may not
    // cover this host's graphroot, and a run that then cannot find the image
    // fails with exit 125 instead of skipping.
    if let Some(reason) = real_podman_skip_reason(&image, Some(home_dir.path())) {
        eprintln!("skipping real podman test: {reason}");
        return;
    }
    let test_host_env = HostEnv {
        home: home_dir.path().to_path_buf(),
        path: real_host.path,
        user: real_host.user,
        transient_units: cfg!(target_os = "linux"),
    };

    let server = TestServer::start_with_image(
        true,
        3600,
        Some(test_host_env),
        Arc::new(NoPower),
        1 << 30,
        DEFAULT_RUN_MAX_SEED_BYTES,
        Some(image.clone()),
    );

    let fixture = GitFixture::new(&[("README.md", "hello\n")]);
    let repo = "https://example.invalid/real-podman.git";
    let upload_req = RunUploadRequest::new(
        "real-podman-ok",
        repo,
        Some(base64::encode(&fixture.bundle)),
        None,
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/upload",
        Some(&serde_json::to_vec(&upload_req).unwrap()),
    );
    assert_eq!(status, 200);

    let mut env = BTreeMap::new();
    env.insert("RUSTUP_TOOLCHAIN".to_string(), "1.97.1".to_string());
    let ok_req = RunStartRequest::new(
        "real-podman-ok",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "grep -q 'retry = 2' \"$HOME/.cargo/config.toml\" && test ! -e \"$HOME/.cargo/credentials.toml\" && test ! -e \"$HOME/.cargo/credentials\" && echo persisted > \"$HOME/.cargo/new-top-level.txt\" && echo podman-ok:$RUSTUP_TOOLCHAIN".to_string(),
        ],
        env,
        30_000,
        0,
        RunOwner::Worktree("wt-real-podman".to_string()),
    );
    let ok_result = run_and_wait(&server, &ok_req);
    assert_eq!(ok_result.outcome, RunOutcome::Exited { code: 0 });
    assert_eq!(ok_result.image.as_deref(), Some(image.as_str()));

    // A subsequent real-container run in a DIFFERENT slot (slot 1) sees the
    // newly created top-level Cargo file from slot 0 via the volume-wide shared
    // Barge Cargo home (`barged/cargo-home/shared`).
    let cargo_read_req = RunStartRequest::new(
        "real-podman-cargo-read",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "grep -q persisted \"$HOME/.cargo/new-top-level.txt\"".to_string(),
        ],
        BTreeMap::new(),
        30_000,
        1,
        RunOwner::Worktree("wt-real-podman-slot1".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &cargo_read_req).outcome,
        RunOutcome::Exited { code: 0 }
    );

    // Concurrent real-container lock exclusion: start slot 0 before host
    // `.package-cache` exists, touch host `.package-cache` while slot 0 holds
    // an exclusive flock, and confirm slot 1 cannot acquire a separate lock.
    let _ = fs::remove_file(cargo_home.join(".package-cache"));
    let real_lock_gate = cargo_home.join("registry/real-lock-release");
    let real_slot0_lock = RunStartRequest::new(
        "real-podman-lock-slot0",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "python3".to_string(),
            "-c".to_string(),
            format!(
                "import fcntl, os, time\np = os.path.join(os.environ['HOME'], '.cargo', '.package-cache')\nf = open(p, 'a+b')\nfcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\nprint('real-lock-held', flush=True)\nwhile not os.path.exists({gate:?}):\n    time.sleep(0.05)\n",
                gate = real_lock_gate.to_string_lossy()
            ),
        ],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-real-lock-0".to_string()),
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&real_slot0_lock).unwrap()),
    );
    assert_eq!(status, 202);
    let _real_lock_stream =
        wait_for_stream_output(server.addr, "real-podman-lock-slot0", "real-lock-held");
    let _host_touch = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(cargo_home.join(".package-cache"))
        .unwrap();
    let real_slot1_lock = RunStartRequest::new(
        "real-podman-lock-slot1",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "python3".to_string(),
            "-c".to_string(),
            "import fcntl, os, sys\np = os.path.join(os.environ['HOME'], '.cargo', '.package-cache')\nf = open(p, 'a+b')\ntry:\n    fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\n    sys.exit(1)\nexcept BlockingIOError:\n    sys.exit(0)\n"
                .to_string(),
        ],
        BTreeMap::new(),
        30_000,
        1,
        RunOwner::Worktree("wt-real-lock-1".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &real_slot1_lock).outcome,
        RunOutcome::Exited { code: 0 }
    );
    fs::write(&real_lock_gate, b"release").unwrap();
    assert_eq!(
        server.wait_for_result("real-podman-lock-slot0").outcome,
        RunOutcome::Exited { code: 0 }
    );

    // Concurrent atomic replacement of `~/.cargo/credentials.toml` AND creation
    // of a new `credentials.*` variant on the host while a container is running
    // must NEVER expose either file inside the container.
    let gate_file = home_dir.child(".cargo/registry/concurrent-gate");
    let concurrent_req = RunStartRequest::new(
        "real-podman-concurrent-cred",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!(
                "echo cred-ready; while [ ! -f \"{gate}\" ]; do sleep 0.05; done; test ! -e \"$HOME/.cargo/credentials.toml\" && test ! -e \"$HOME/.cargo/credentials.prod\"",
                gate = gate_file.display()
            ),
        ],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-real-podman".to_string()),
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&concurrent_req).unwrap()),
    );
    assert_eq!(status, 202);
    let _cred_stream =
        wait_for_stream_output(server.addr, "real-podman-concurrent-cred", "cred-ready");
    let tmp_cred = cargo_home.join("credentials.toml.tmp");
    fs::write(&tmp_cred, "[registry]\ntoken = \"atomic-secret\"\n").unwrap();
    fs::rename(&tmp_cred, cargo_home.join("credentials.toml")).unwrap();
    fs::write(
        cargo_home.join("credentials.prod"),
        "[registry]\ntoken = \"variant-secret\"\n",
    )
    .unwrap();
    fs::write(&gate_file, b"go").unwrap();
    assert_eq!(
        server
            .wait_for_result("real-podman-concurrent-cred")
            .outcome,
        RunOutcome::Exited { code: 0 }
    );

    // Cleaning all entries inside the bind-mounted $TMPDIR (permitted on Linux;
    // removing the mount point itself returns EBUSY) must leave status reporting intact.
    let clean_tmp_req = RunStartRequest::new(
        "real-podman-clean-tmp",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "touch \"$TMPDIR/a\" \"$TMPDIR/.b\" && find \"$TMPDIR\" -mindepth 1 -delete && exit 0"
                .to_string(),
        ],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-real-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &clean_tmp_req).outcome,
        RunOutcome::Exited { code: 0 }
    );

    let exit_143_req = RunStartRequest::new(
        "real-podman-exit-143",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 143".to_string(),
        ],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-real-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &exit_143_req).outcome,
        RunOutcome::Exited { code: 143 }
    );

    let sigterm_req = RunStartRequest::new(
        "real-podman-sigterm",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "kill -TERM $$".to_string(),
        ],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-real-podman".to_string()),
    );
    assert_eq!(
        run_and_wait(&server, &sigterm_req).outcome,
        RunOutcome::Signalled { signal: 15 }
    );

    let real_sigterm_marker = cargo_home.join("registry/real-cancel-sigterm-seen.txt");
    let cancel_req = RunStartRequest::new(
        "real-podman-cancel",
        repo,
        &fixture.head,
        &fixture.tree,
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            format!(
                "trap 'echo got-sigterm > \"{}\"; exit 0' TERM; echo ready; while true; do sleep 0.05; done",
                real_sigterm_marker.display()
            ),
        ],
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-real-podman".to_string()),
    );
    let (status, _) = server.request(
        "POST",
        "/v1/runs/start",
        Some(&serde_json::to_vec(&cancel_req).unwrap()),
    );
    assert_eq!(status, 202);

    // Wait deterministically for the container command to emit "ready" before
    // requesting cancellation.
    let _cancel_stream = wait_for_stream_output(server.addr, "real-podman-cancel", "ready");

    let cancel_body = serde_json::to_vec(&RunCancelRequest::default()).unwrap();
    let (status, _) = server.request(
        "POST",
        "/v1/runs/real-podman-cancel/cancel",
        Some(&cancel_body),
    );
    assert_eq!(status, 200);
    let cancelled_result = server.wait_for_result("real-podman-cancel");
    assert_eq!(cancelled_result.outcome, RunOutcome::Cancelled);
    assert_eq!(
        fs::read_to_string(&real_sigterm_marker).unwrap().trim(),
        "got-sigterm"
    );

    let ps = Command::new("podman")
        .args([
            "ps",
            "-a",
            "--filter",
            "name=barge-run-cmd-real-podman-cancel",
            "--format",
            "{{.Names}}",
        ])
        .output()
        .unwrap();
    assert!(ps.status.success());
    let leftovers = String::from_utf8_lossy(&ps.stdout);
    assert!(
        leftovers.trim().is_empty(),
        "cancelled run left container behind: {leftovers}"
    );

    // Verify `barged`'s embedded static helper runs in a genuinely shell-less,
    // glibc-less, Python-less `FROM scratch` image.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        struct ScratchImageGuard(String);
        impl Drop for ScratchImageGuard {
            fn drop(&mut self) {
                let _ = Command::new("podman").args(["rmi", "-f", &self.0]).output();
            }
        }

        let scratch_dir = TempDir::new("barged-scratch-image").unwrap();
        let probe_rs = scratch_dir.child("probe.rs");
        let probe_bin = scratch_dir.child("probe");
        let probe_src = r#"
#![no_std]
#![no_main]
use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! { exit(127) }
#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

#[cfg(target_arch = "x86_64")]
global_asm!(".global _start", "_start:", "mov rdi, rsp", "and rsp, -16", "call {e}", e = sym entry);
#[cfg(target_arch = "aarch64")]
global_asm!(".global _start", "_start:", "mov x0, sp", "b {e}", e = sym entry);

#[cfg(target_arch = "x86_64")]
unsafe fn sc2(n: usize, a1: usize, a2: usize) -> isize {
    let r: isize;
    asm!("syscall", inlateout("rax") n => r, in("rdi") a1, in("rsi") a2, lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}
#[cfg(target_arch = "aarch64")]
unsafe fn sc2(n: usize, a1: usize, a2: usize) -> isize {
    let r: isize;
    asm!("svc 0", in("x8") n, inlateout("x0") a1 => r, in("x1") a2, options(nostack));
    r
}

fn exit(code: usize) -> ! {
    #[cfg(target_arch = "x86_64")] const EXIT_GROUP: usize = 231;
    #[cfg(target_arch = "aarch64")] const EXIT_GROUP: usize = 94;
    unsafe { sc2(EXIT_GROUP, code, 0); }
    loop {}
}

fn raise_sigterm() -> ! {
    #[cfg(target_arch = "x86_64")] const GETPID: usize = 39;
    #[cfg(target_arch = "x86_64")] const KILL: usize = 62;
    #[cfg(target_arch = "aarch64")] const GETPID: usize = 172;
    #[cfg(target_arch = "aarch64")] const KILL: usize = 129;
    unsafe {
        let pid = sc2(GETPID, 0, 0) as usize;
        sc2(KILL, pid, 15);
    }
    exit(99)
}

extern "C" fn entry(stack: *const usize) -> ! {
    unsafe {
        let argc = *stack;
        if argc < 2 { exit(0); }
        let arg1 = *(stack.add(2) as *const *const u8);
        match *arg1 {
            b'1' => exit(143),
            b's' => raise_sigterm(),
            _ => exit(0),
        }
    }
}
"#;
        fs::write(&probe_rs, probe_src).unwrap();
        let compile = Command::new("rustc")
            .args([
                "--edition=2021",
                "--crate-type=bin",
                "-C",
                "opt-level=s",
                "-C",
                "panic=abort",
                "-C",
                "relocation-model=static",
                "-C",
                "linker-flavor=ld.lld",
                "-C",
                "linker=rust-lld",
                "-C",
                "link-arg=-static",
                "-C",
                "link-arg=-nostdlib",
                "-o",
            ])
            .arg(&probe_bin)
            .arg(&probe_rs)
            .output()
            .expect("compile static scratch probe");
        assert!(
            compile.status.success(),
            "failed to compile scratch probe:\n{}",
            String::from_utf8_lossy(&compile.stderr)
        );
        fs::write(
            scratch_dir.child("Containerfile"),
            "FROM scratch\nCOPY probe /probe\n",
        )
        .unwrap();

        let scratch_tag = format!("localhost/barge-scratch-test:{}", std::process::id());
        let _guard = ScratchImageGuard(scratch_tag.clone());
        let build = Command::new("podman")
            .args(["build", "-t", &scratch_tag])
            .arg(scratch_dir.path())
            .output()
            .expect("build FROM scratch image");
        assert!(
            build.status.success(),
            "podman build FROM scratch failed:\n{}",
            String::from_utf8_lossy(&build.stderr)
        );

        let scratch_server = TestServer::start_with_image(
            true,
            3600,
            None,
            Arc::new(NoPower),
            1 << 30,
            DEFAULT_RUN_MAX_SEED_BYTES,
            Some(scratch_tag),
        );
        let upload_req = RunUploadRequest::new(
            "scratch-ok",
            repo,
            Some(base64::encode(&fixture.bundle)),
            None,
        );
        let (status, _) = scratch_server.request(
            "POST",
            "/v1/runs/upload",
            Some(&serde_json::to_vec(&upload_req).unwrap()),
        );
        assert_eq!(status, 200);

        for (id, arg, expected) in [
            ("scratch-ok", None, RunOutcome::Exited { code: 0 }),
            ("scratch-143", Some("143"), RunOutcome::Exited { code: 143 }),
            (
                "scratch-sigterm",
                Some("sigterm"),
                RunOutcome::Signalled { signal: 15 },
            ),
        ] {
            let mut argv = vec!["/probe".to_string()];
            if let Some(a) = arg {
                argv.push(a.to_string());
            }
            let req = RunStartRequest::new(
                id,
                repo,
                &fixture.head,
                &fixture.tree,
                argv,
                BTreeMap::new(),
                30_000,
                0,
                RunOwner::Worktree("wt-scratch".to_string()),
            );
            assert_eq!(
                run_and_wait(&scratch_server, &req).outcome,
                expected,
                "FROM scratch run {id}"
            );
        }
    }
}

fn write_phase_fake_podman(bin_dir: &Path, argv_log: &Path, env_log: &Path) {
    write_fake_podman(
        bin_dir,
        &format!(
            r#"#!/bin/sh
case "$1" in
  image)
    if [ "$2" = "exists" ]; then exit 0; fi
    if [ "$2" = "inspect" ]; then echo "sha256:fetchtest012345"; exit 0; fi
    exit 1
    ;;
  run)
    for arg in "$@"; do
      printf '%s\n' "$arg" >> "{log}"
    done
    printf '%s\n' "---END-RUN---" >> "{log}"
    shift
    workdir=""
    helper=""
    status_host=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --entrypoint=|--rm|--init|--userns=*|--network=*|--security-opt=*|--label=*|--pull=never|--timeout=*|--interactive) shift ;;
        --name|--tmpfs) shift 2 ;;
        --volume)
          case "$2" in
            *:/.barge-exec:ro) helper="${{2%:/.barge-exec:ro}}" ;;
            *:/.barge-status) status_host="${{2%:/.barge-status}}" ;;
          esac
          shift 2
          ;;
        --env-file)
          while IFS= read -r entry; do
            export "$entry"
            printf '%s\n' "$entry" >> "{env_log}"
          done < "$2"
          printf '%s\n' "---END-ENV---" >> "{env_log}"
          shift 2
          ;;
        --workdir) workdir="$2"; shift 2 ;;
        *) break ;;
      esac
    done
    shift
    if [ "$1" = "/.barge-exec" ] && [ -n "$helper" ]; then
      shift
      sub="$1"
      shift
      st="$1"
      shift
      if [ "$st" = "/.barge-status" ] && [ -n "$status_host" ]; then
        st="$status_host"
      fi
      cd "$workdir"
      exec "$helper" "$sub" "$st" "$@"
    fi
    cd "$workdir"
    exec "$@"
    ;;
  stop|kill|rm)
    exit 0
    ;;
esac
exit 1
"#,
            log = argv_log.display(),
            env_log = env_log.display()
        ),
    );
}

#[test]
fn v2_podman_mounts_the_same_generic_places_for_both_phases() {
    const IMAGE: &str = "localhost/barge-run:test";
    let env_dir = TempDir::new("barged-v2-image").unwrap();
    let bin_dir = env_dir.child("bin");
    let home = env_dir.child("home");
    let argv_log = env_dir.child("argv.log");
    let env_log = env_dir.child("env.log");
    for dir in [&bin_dir, &home.join(".cargo/bin"), &home.join(".rustup")] {
        fs::create_dir_all(dir).unwrap();
    }
    write_phase_fake_podman(&bin_dir, &argv_log, &env_log);
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            volume: Some("Builds".into()),
            log_retention_s: 60,
            images: BTreeMap::from([("custom".into(), IMAGE.into())]),
            ..RunsConfig::default()
        },
        Some(HostEnv {
            home: home.clone(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "test".into(),
            // This fake runs in the same namespace as the test server.
            transient_units: false,
        }),
        Arc::new(NoPower),
        None,
    );
    let fixture = GitFixture::new(&[
        ("Cargo.lock", ""),
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"never-probe-this\"\n",
        ),
    ]);
    let repo = "https://example.invalid/generic-image.git";
    upload_bundle(&server, "seed-generic-image", repo, &fixture);
    let mut request = sleep_run("generic-image", repo, &fixture, 0, 10_000);
    request.version = RunVersion::V2;
    request.image = Some("custom".into());
    request.prepare = Some(shell_argv(r#"touch "$BARGE_SCRATCH_DIR/prepared""#));
    request.command = shell_argv(r#"test -f "$BARGE_SCRATCH_DIR/prepared""#);
    request.command_offline = true;
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");
    assert_eq!(result.image.as_deref(), Some(IMAGE));

    let argv = fs::read_to_string(argv_log).unwrap();
    let phases: Vec<_> = argv
        .split_terminator("---END-RUN---\n")
        .map(|phase| phase.lines().collect::<Vec<_>>())
        .collect();
    let [prepare, command] = phases.as_slice() else {
        panic!("expected exactly two Podman runs, got {argv}");
    };
    assert!(
        prepare.contains(&IMAGE) && command.contains(&IMAGE),
        "{argv}"
    );
    assert!(prepare.contains(&"barge-run-prep-generic-image"));
    assert!(prepare.contains(&"--network=host"));
    assert!(command.contains(&"barge-run-cmd-generic-image"));
    assert!(command.contains(&"--network=none"));
    let env = fs::read_to_string(env_log).unwrap();
    let environments: Vec<_> = env.split_terminator("---END-ENV---\n").collect();
    let [prepare_env, command_env] = environments.as_slice() else {
        panic!("expected both phases to load their environment")
    };
    for key in [
        "BARGE_WORK_DIR",
        "BARGE_SCRATCH_DIR",
        "BARGE_CACHE_DIR",
        "BARGE_SHARED_CACHE_DIR",
    ] {
        let prefix = format!("{key}=");
        let path = prepare_env
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap();
        assert!(command_env
            .lines()
            .any(|line| line == format!("{key}={path}")));
        let mount = format!("{path}:{path}");
        for phase in [prepare, command] {
            assert!(phase
                .windows(2)
                .any(|pair| pair == ["--volume", mount.as_str()]));
        }
    }
    assert!(!env.contains("CARGO_"));
    assert!(!argv.contains(".cargo"));
    assert!(!argv.contains(".rustup"));
    assert!(!server.volume_mount.join("barged/cargo-home").exists());
}

#[test]
fn cwd_runs_both_phases_in_subdirectory_and_refuses_invalid_missing_or_escaped() {
    use barge::run::{OutputSpec, OutputStatus};

    let server = TestServer::start(true, 60, None);

    // 1. Capability advertisement is opt-in via `?runs=1`.
    let (status, base_state) = server.request("GET", "/v1/state", None);
    assert_eq!(status, 200, "{base_state}");
    let base_doc: barge_machine::State = serde_json::from_str(&base_state).unwrap();
    assert!(base_doc.run_capabilities.is_empty());

    let (status, runs_state) = server.request("GET", "/v1/state?runs=1", None);
    assert_eq!(status, 200, "{runs_state}");
    let runs_doc: barge_machine::State = serde_json::from_str(&runs_state).unwrap();
    assert!(runs_doc.run_capabilities.iter().any(|cap| cap == "cwd"));
    assert!(runs_doc.run_capabilities.iter().any(|cap| cap == "images"));
    assert!(runs_doc.run_images.is_empty());
    assert!(!runs_state.contains("run_images"), "{runs_state}");
    assert!(runs_doc
        .run_capabilities
        .iter()
        .any(|cap| cap == "env_places"));

    // 2. Materialized tree with nested directory, file, and symlink pointing outside.
    let outside = server._temp.folder("outside-tree").unwrap();
    let repo_dir = server._temp.folder("cwd-git-repo").unwrap();
    git(&repo_dir, &["init", "-q", "-b", "main"]);
    git(&repo_dir, &["config", "user.name", "Test"]);
    git(&repo_dir, &["config", "user.email", "test@example.invalid"]);
    fs::create_dir_all(repo_dir.join("crates/app")).unwrap();
    fs::write(repo_dir.join("root.txt"), "root\n").unwrap();
    fs::write(repo_dir.join("crates/app/sub.txt"), "sub\n").unwrap();
    std::os::unix::fs::symlink(&outside, repo_dir.join("escape")).unwrap();
    std::os::unix::fs::symlink(".git", repo_dir.join("git_link")).unwrap();
    git(&repo_dir, &["add", "-A"]);
    git(&repo_dir, &["commit", "-q", "-m", "init"]);
    let head = git_out(&repo_dir, &["rev-parse", "HEAD"]);
    let tree = git_out(&repo_dir, &["write-tree"]);
    let bundle_path = server._temp.child("cwd-repo.bundle");
    git(
        &repo_dir,
        &[
            "bundle",
            "create",
            bundle_path.to_str().unwrap(),
            "refs/heads/main",
        ],
    );
    let fixture = GitFixture {
        _temp: TempDir::new("cwd-git-fixture").unwrap(),
        dir: repo_dir,
        head,
        tree,
        bundle: fs::read(&bundle_path).unwrap(),
    };
    let repo = "https://example.invalid/cwd-test.git";
    upload_bundle(&server, "seed-cwd", repo, &fixture);

    // 3. Invalid syntax on POST /v1/runs/start returns 400 naming `cwd`.
    for bad in ["/abs", "../escape", "a//b", ".git", ".git/hooks"] {
        let mut req = sleep_run("bad-cwd", repo, &fixture, 0, 10_000);
        req.cwd = Some(bad.to_owned());
        let (status, body) = server.post_json("/v1/runs/start", &req);
        assert_eq!(status, 400, "{bad:?}: {body}");
        assert!(body.contains("cwd"), "{bad:?}: {body}");
    }

    // 4. v2 prepare and command both start in `crates/app`, while BARGE_WORK_DIR
    //    and declared outputs stay rooted at the checkout root.
    let mut v2 = sleep_run("v2-cwd", repo, &fixture, 0, 10_000);
    v2.version = RunVersion::V2;
    v2.cwd = Some("crates/app".to_owned());
    v2.prepare = Some(shell_argv(
        r#"
        set -eu
        test -f sub.txt
        test "$(pwd -P)" = "$(cd "$BARGE_WORK_DIR/crates/app" && pwd -P)"
        printf 'prep\n' > "$BARGE_WORK_DIR/prep.out"
        "#,
    ));
    v2.command = shell_argv(
        r#"
        set -eu
        test -f sub.txt
        test "$(pwd -P)" = "$(cd "$BARGE_WORK_DIR/crates/app" && pwd -P)"
        test -f "$BARGE_WORK_DIR/prep.out"
        printf 'cmd\n' > "$BARGE_WORK_DIR/cmd.out"
        "#,
    );
    v2.outputs = vec![OutputSpec {
        path: "cmd.out".to_owned(),
        max_bytes: 64,
    }];
    v2.outputs_max_bytes = Some(64);
    let result = run_and_wait(&server, &v2);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");
    assert_eq!(result.cwd.as_deref(), Some("crates/app"));
    assert_eq!(result.outputs.len(), 1);
    assert_eq!(result.outputs[0].status, OutputStatus::Collected);

    // 5. v1 command also honours `cwd`.
    let mut v1 = sleep_run("v1-cwd", repo, &fixture, 0, 10_000);
    v1.version = RunVersion::V1;
    v1.cwd = Some("crates/app".to_owned());
    v1.command = shell_argv("test -f sub.txt && test ! -f root.txt");
    let v1_result = run_and_wait(&server, &v1);
    assert_eq!(
        v1_result.outcome,
        RunOutcome::Exited { code: 0 },
        "{v1_result:?}"
    );
    assert_eq!(v1_result.cwd.as_deref(), Some("crates/app"));

    // 6. Missing directory, non-directory, symlink escape, and .git symlink
    //    are refused at Syncing, naming `cwd`.
    for (id, cwd, needle) in [
        ("missing-cwd", "crates/missing", "does not exist"),
        ("file-cwd", "root.txt", "not a directory"),
        ("escape-cwd", "escape", "outside checkout"),
        ("git-link-cwd", "git_link", ".git"),
    ] {
        let mut bad = sleep_run(id, repo, &fixture, 0, 10_000);
        bad.version = RunVersion::V2;
        bad.cwd = Some(cwd.to_owned());
        let res = run_and_wait(&server, &bad);
        assert!(
            matches!(
                res.outcome,
                RunOutcome::Infrastructure {
                    stage: RunStage::Syncing,
                    ref reason,
                } if reason.contains("cwd") && reason.contains(needle)
            ),
            "{id}: expected Syncing Infrastructure naming cwd ({needle}), got {res:?}"
        );
    }
}

#[test]
fn run_remote_refuses_daemon_without_cwd_capability() {
    use barge::run::{Fallback, PlatformConstraint, Resolution, RunOwner, RunRequest, RunSource};
    use barge::{Barge, FakeOs};
    use barge_machine::{run_remote, Machine, Registry};

    // Daemon with runs disabled (does not advertise "cwd" in run_capabilities),
    // mimicking an older daemon without `cwd` support.
    let server = TestServer::start(false, 60, None);
    let client_state = server._temp.child("client-state");
    let checkout = server._temp.folder("local-checkout").unwrap();
    let barge = Barge::open_with(
        &client_state,
        Arc::new(FakeOs::new()),
        Arc::new(barge::ManualClock::new(1_000)),
    )
    .unwrap();
    Registry::open(&client_state)
        .unwrap()
        .add(
            Machine::new_without_mac("old-pc", "127.0.0.1")
                .unwrap()
                .with_daemon_port(server.addr.port())
                .unwrap(),
        )
        .unwrap();
    Registry::open(&client_state)
        .unwrap()
        .pair("old-pc", &auth::hex(&TEST_RUN_CLIENT_KEY))
        .unwrap();
    fs::write(
        client_state.join("run-targets.json"),
        serde_json::json!({"remote": [{
            "machine": "old-pc",
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "max": 1
        }]})
        .to_string(),
    )
    .unwrap();

    let request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        version: RunVersion::V2,
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: "https://example.invalid/old.git".to_owned(),
            base: "a".repeat(40),
            tree: "b".repeat(40),
            bundle: None,
            archive: None,
            patch: None,
        },
        command: vec!["true".to_owned()],
        cwd: Some("crates/app".to_owned()),
        env: BTreeMap::new(),
        env_place_defaults: BTreeMap::new(),
        budget: Duration::from_secs(10),
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner: RunOwner::Checkout(checkout),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        submodules: None,
    };

    // Probe skips the awake daemon because it does not advertise `"cwd"`.
    let denied = barge_machine::run_preview(&barge, &request).unwrap();
    assert!(
        matches!(
            denied,
            barge::run::RunPreview::Denied {
                reason: barge::run::DenyReason::MachinesFiltered { ref detail },
                ..
            } if detail.contains("old-pc: cwd needs a newer barged")
        ),
        "expected placement to skip old daemon, got {denied:?}"
    );

    // Even if resolved offline via slot-only `Barge::run_resolve`, `run_remote`
    // refuses after reading `state_with_runs()` instead of sending the run.
    let Resolution::Remote { lease, .. } = barge.run_resolve(&request, None, &mut |_| {}).unwrap()
    else {
        panic!("expected offline slot-only lease");
    };
    let result = run_remote(&lease, &request, &mut |_| {}).unwrap();
    let id = lease.id().to_owned();
    drop(lease);
    barge.machine_return(&id).unwrap();

    assert!(
        matches!(
            result.outcome,
            RunOutcome::Infrastructure {
                stage: RunStage::Syncing,
                ref reason,
            } if reason.contains("cwd")
        ),
        "expected run_remote to refuse old daemon without cwd, got {result:?}"
    );
}

fn init_bare_mirror_from(src: &Path, dest: &Path) {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let out = Command::new("git")
        .args([
            "clone",
            "--bare",
            "--quiet",
            src.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git clone --bare failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_file_sub(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git -c protocol.file.allow=always {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn build_sub_fixture(
    root: &Path,
    name: &str,
    files: &[(&str, &str)],
    children: &[(&str, &str)],
) -> (PathBuf, PathBuf, String) {
    let work = root.join(format!("{name}-work"));
    let bare = root.join(format!("{name}.git"));
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet"]);
    git(&work, &["config", "user.name", "Test"]);
    git(&work, &["config", "user.email", "test@example.invalid"]);
    for (rel, body) in files {
        let path = work.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "init", "--quiet"]);
    for (sub_path, sub_url) in children {
        git_file_sub(&work, &["submodule", "add", "--quiet", sub_url, sub_path]);
    }
    if !children.is_empty() {
        git(&work, &["commit", "-m", "add submodules", "--quiet"]);
    }
    let head = git_out(&work, &["rev-parse", "HEAD"]);
    init_bare_mirror_from(&work, &bare);
    (work, bare, head)
}

#[test]
fn v2_submodules_checkout_materialises_nested_submodules_and_cleans_removed_ones() {
    let server = TestServer::start(true, 60, None);
    let tmp = TempDir::new("barged-submodules-nested").unwrap();
    let (_, leaf_bare, leaf_head) =
        build_sub_fixture(tmp.path(), "leaf", &[("leaf.txt", "from-leaf\n")], &[]);
    let leaf_url = format!("file://{}", leaf_bare.display());
    let (_, mid_bare, mid_head) = build_sub_fixture(
        tmp.path(),
        "mid",
        &[("mid.txt", "from-mid\n")],
        &[("vendor/leaf", &leaf_url)],
    );
    let mid_url = format!("file://{}", mid_bare.display());
    let (super_work, _super_bare, super_head) = build_sub_fixture(
        tmp.path(),
        "super",
        &[("app.txt", "from-super\n")],
        &[("ext/mid", &mid_url)],
    );
    let super_tree = git_out(&super_work, &["write-tree"]);
    let bundle_path = tmp.child("super.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let bundle = fs::read(&bundle_path).unwrap();

    // /v1/state omits run_capabilities; /v1/state?runs=1 advertises "submodules".
    let (_s1, plain_state) = server.request("GET", "/v1/state", None);
    assert!(!plain_state.contains("run_capabilities"), "{plain_state}");
    let (_s2, runs_state) = server.request("GET", "/v1/state?runs=1", None);
    let parsed_state: barge_machine::State = serde_json::from_str(&runs_state).unwrap();
    assert!(
        parsed_state
            .run_capabilities
            .iter()
            .any(|cap| cap == "submodules"),
        "{parsed_state:?}"
    );

    let repo = "https://example.invalid/nested-super.git";
    let (up_status, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new("seed-nested-1", repo, Some(base64::encode(&bundle)), None),
    );
    assert_eq!(up_status, 200);

    let fixture_stub = GitFixture {
        _temp: TempDir::new("stub").unwrap(),
        dir: super_work.clone(),
        head: super_head.clone(),
        tree: super_tree.clone(),
        bundle: bundle.clone(),
    };
    let mut request = sleep_run("nested-sub-1", repo, &fixture_stub, 0, 30_000);
    request.version = RunVersion::V2;
    request.submodules = Some(SubmoduleMode::Checkout);
    request.command = shell_argv(&format!(
        r#"
test "$(cat app.txt)" = "from-super"
test "$(cat ext/mid/mid.txt)" = "from-mid"
test "$(cat ext/mid/vendor/leaf/leaf.txt)" = "from-leaf"
test "$(git -C ext/mid rev-parse HEAD)" = "{mid_head}"
test "$(git -C ext/mid/vendor/leaf rev-parse HEAD)" = "{leaf_head}"
"#
    ));
    let result = run_and_wait(&server, &request);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");

    // Second commit removes `ext/mid`: reuses same warm slot and cleans nested `.git`.
    git(&super_work, &["rm", "-f", "ext/mid", ".gitmodules"]);
    git(&super_work, &["commit", "-m", "drop submodule", "--quiet"]);
    let super_head2 = git_out(&super_work, &["rev-parse", "HEAD"]);
    let super_tree2 = git_out(&super_work, &["write-tree"]);
    let bundle2_path = tmp.child("super2.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle2_path.to_str().unwrap(), "HEAD"],
    );
    let bundle2 = fs::read(&bundle2_path).unwrap();
    let (up2, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new("seed-nested-2", repo, Some(base64::encode(&bundle2)), None),
    );
    assert_eq!(up2, 200);
    let mut req2 = RunStartRequest::new(
        "nested-sub-2",
        repo,
        &super_head2,
        &super_tree2,
        shell_argv("test ! -e ext/mid && test ! -e .gitmodules"),
        BTreeMap::new(),
        30_000,
        0,
        request.owner.clone(),
    );
    req2.version = RunVersion::V2;
    req2.submodules = None;
    let res2 = run_and_wait(&server, &req2);
    assert_eq!(res2.outcome, RunOutcome::Exited { code: 0 }, "{res2:?}");
}

fn submodule_error_fixture(name: &str) -> (TempDir, HostEnv) {
    let tmp = TempDir::new(name).unwrap();
    let home = tmp.child("host-home");
    fs::create_dir_all(&home).unwrap();
    let host_env = HostEnv {
        home,
        path: std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
        user: "tester".to_string(),
        transient_units: false,
    };
    (tmp, host_env)
}

#[test]
fn v2_submodules_missing_commit_names_path_and_url() {
    let (tmp, host_env) = submodule_error_fixture("barged-submodules-missing-commit");
    let server = TestServer::start(true, 60, Some(host_env));
    let (sub_work, sub_bare, _) =
        build_sub_fixture(tmp.path(), "missing-sub", &[("f.txt", "v1\n")], &[]);
    let sub_url = format!("file://{}", sub_bare.display());
    // Add an unpushed commit in sub_work, and reference it in super.
    fs::write(sub_work.join("f.txt"), "unpushed\n").unwrap();
    git(&sub_work, &["add", "f.txt"]);
    git(&sub_work, &["commit", "-m", "unpushed", "--quiet"]);
    let unpushed_oid = git_out(&sub_work, &["rev-parse", "HEAD"]);

    let (super_work, _, _) = build_sub_fixture(tmp.path(), "super-miss", &[("a.txt", "a\n")], &[]);
    git_file_sub(
        &super_work,
        &["submodule", "add", "--quiet", &sub_url, "sub/missing"],
    );
    git(
        &super_work,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{unpushed_oid},sub/missing"),
        ],
    );
    git(&super_work, &["commit", "-m", "missing oid", "--quiet"]);
    let head = git_out(&super_work, &["rev-parse", "HEAD"]);
    let tree = git_out(&super_work, &["write-tree"]);
    let bundle_path = tmp.child("miss.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let repo = "https://example.invalid/super-miss.git";
    server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-miss",
            repo,
            Some(base64::encode(&fs::read(&bundle_path).unwrap())),
            None,
        ),
    );
    let mut req = RunStartRequest::new(
        "run-miss",
        repo,
        &head,
        &tree,
        shell_argv("false"),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-miss".into()),
    );
    req.version = RunVersion::V2;
    req.submodules = Some(SubmoduleMode::Checkout);
    let result = run_and_wait(&server, &req);
    match &result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(*stage, RunStage::Preparing);
            assert!(reason.contains("sub/missing"), "{reason}");
            assert!(reason.contains(&sub_url), "{reason}");
        }
        other => panic!("expected Preparing failure, got {other:?}"),
    }
}

#[test]
fn v2_submodules_exceeded_byte_cap_names_path_and_url() {
    let (tmp, host_env) = submodule_error_fixture("barged-submodules-byte-cap");
    let server = TestServer::start_with_run_config(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Managed),
            volume: Some("Builds".to_string()),
            max_submodule_bytes: 64,
            ..RunsConfig::default()
        },
        Some(host_env),
        Arc::new(NoPower),
        None,
    );
    let big_payload = "x".repeat(4096);
    let (_, big_bare, _) =
        build_sub_fixture(tmp.path(), "big-sub", &[("big.txt", &big_payload)], &[]);
    let big_url = format!("file://{}", big_bare.display());
    let (super_work, _, _) = build_sub_fixture(
        tmp.path(),
        "super-cap",
        &[("root.txt", "ok\n")],
        &[("deps/big", &big_url)],
    );
    let head = git_out(&super_work, &["rev-parse", "HEAD"]);
    let tree = git_out(&super_work, &["write-tree"]);
    let bundle_path = tmp.child("cap.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let repo = "https://example.invalid/super-cap.git";
    server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-cap",
            repo,
            Some(base64::encode(&fs::read(&bundle_path).unwrap())),
            None,
        ),
    );
    let mut req = RunStartRequest::new(
        "run-cap",
        repo,
        &head,
        &tree,
        shell_argv("false"),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-cap".into()),
    );
    req.version = RunVersion::V2;
    req.submodules = Some(SubmoduleMode::Checkout);
    let result = run_and_wait(&server, &req);
    match &result.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(*stage, RunStage::Preparing);
            assert!(reason.contains("deps/big"), "{reason}");
            assert!(reason.contains(&big_url), "{reason}");
            assert!(reason.contains("max_submodule_bytes"), "{reason}");
        }
        other => panic!("expected cap failure, got {other:?}"),
    }
}

#[test]
fn v2_submodules_resolve_relative_urls_against_network_repositories() {
    let (tmp, host_env) = submodule_error_fixture("barged-submodules-relative-url");
    let rel_remotes = tmp.child("rel-remotes");
    let (_, rel_bare, rel_head) =
        build_sub_fixture(&rel_remotes, "rel-sub", &[("rel.txt", "relative\n")], &[]);
    let rel_abs_url = format!("file://{}", rel_bare.display());
    let (super_work, _, _) = build_sub_fixture(
        tmp.path(),
        "super-rel",
        &[("root.txt", "root\n")],
        &[("vendor/rel", &rel_abs_url)],
    );
    git(
        &super_work,
        &[
            "config",
            "--file",
            ".gitmodules",
            "submodule.vendor/rel.url",
            "../rel-sub.git",
        ],
    );
    git(&super_work, &["add", ".gitmodules"]);
    git(
        &super_work,
        &["commit", "-m", "use relative url", "--quiet"],
    );
    let head = git_out(&super_work, &["rev-parse", "HEAD"]);
    let tree = git_out(&super_work, &["write-tree"]);
    let bundle_path = tmp.child("rel.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let bundle = fs::read(&bundle_path).unwrap();

    fs::write(
        host_env.home.join(".gitconfig"),
        format!(
            "[url \"file://{}/\"]\n\tinsteadOf = https://example.invalid/team/\n",
            rel_remotes.display()
        ),
    )
    .unwrap();
    let server = TestServer::start(true, 60, Some(host_env));

    // Local/non-network repo fails naming the submodule.
    let local_repo = super_work.to_string_lossy().into_owned();
    server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-rel-bad",
            &local_repo,
            Some(base64::encode(&bundle)),
            None,
        ),
    );
    let mut bad_req = RunStartRequest::new(
        "run-rel-bad",
        &local_repo,
        &head,
        &tree,
        shell_argv("false"),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-rel".into()),
    );
    bad_req.version = RunVersion::V2;
    bad_req.submodules = Some(SubmoduleMode::Checkout);
    let bad_res = run_and_wait(&server, &bad_req);
    match &bad_res.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(*stage, RunStage::Preparing);
            assert!(reason.contains("vendor/rel"), "{reason}");
        }
        other => panic!("expected relative URL failure on non-network repo, got {other:?}"),
    }

    // Network repo resolves ../rel-sub.git to https://example.invalid/team/rel-sub.git.
    let net_repo = "https://example.invalid/team/super.git";
    server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new("seed-rel-ok", net_repo, Some(base64::encode(&bundle)), None),
    );
    let mut ok_req = RunStartRequest::new(
        "run-rel-ok",
        net_repo,
        &head,
        &tree,
        shell_argv(&format!(
            "test \"$(cat vendor/rel/rel.txt)\" = relative && test \"$(git -C vendor/rel rev-parse HEAD)\" = \"{rel_head}\""
        )),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-rel-ok".into()),
    );
    ok_req.version = RunVersion::V2;
    ok_req.submodules = Some(SubmoduleMode::Checkout);
    let ok_res = run_and_wait(&server, &ok_req);
    assert_eq!(ok_res.outcome, RunOutcome::Exited { code: 0 }, "{ok_res:?}");
}

#[test]
fn v2_submodules_accept_four_nested_checkouts_and_refuse_five() {
    let (tmp, host_env) = submodule_error_fixture("barged-submodules-depth-cap");
    let server = TestServer::start(true, 60, Some(host_env));
    let (_, l5_bare, _) = build_sub_fixture(tmp.path(), "d5", &[("d.txt", "5\n")], &[]);
    let (_, l4_bare, _) = build_sub_fixture(
        tmp.path(),
        "d4",
        &[("d.txt", "4\n")],
        &[("n5", &format!("file://{}", l5_bare.display()))],
    );
    let (_, l3_bare, _) = build_sub_fixture(
        tmp.path(),
        "d3",
        &[("d.txt", "3\n")],
        &[("n4", &format!("file://{}", l4_bare.display()))],
    );
    let (_, l2_bare, _) = build_sub_fixture(
        tmp.path(),
        "d2",
        &[("d.txt", "2\n")],
        &[("n3", &format!("file://{}", l3_bare.display()))],
    );
    let (ok4_work, l1_bare, ok4_head) = build_sub_fixture(
        tmp.path(),
        "d1",
        &[("d.txt", "1\n")],
        &[("n2", &format!("file://{}", l2_bare.display()))],
    );

    // Start at d1 for four nested checkouts. The depth-five case adds one
    // parent to this same chain.
    let ok4_tree = git_out(&ok4_work, &["write-tree"]);
    let ok4_bundle = tmp.child("d4.bundle");
    git(
        &ok4_work,
        &["bundle", "create", ok4_bundle.to_str().unwrap(), "HEAD"],
    );
    let repo4 = "https://example.invalid/depth4.git";
    server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-d4",
            repo4,
            Some(base64::encode(&fs::read(&ok4_bundle).unwrap())),
            None,
        ),
    );
    let mut req4 = RunStartRequest::new(
        "run-d4",
        repo4,
        &ok4_head,
        &ok4_tree,
        shell_argv("test \"$(cat n2/n3/n4/n5/d.txt)\" = 5"),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-d4".into()),
    );
    req4.version = RunVersion::V2;
    req4.submodules = Some(SubmoduleMode::Checkout);
    let res4 = run_and_wait(&server, &req4);
    assert_eq!(res4.outcome, RunOutcome::Exited { code: 0 }, "{res4:?}");

    // Depth 5 fails.
    let (bad5_work, _, _) = build_sub_fixture(
        tmp.path(),
        "super-d5",
        &[("d.txt", "s5\n")],
        &[("n1", &format!("file://{}", l1_bare.display()))],
    );
    let bad5_head = git_out(&bad5_work, &["rev-parse", "HEAD"]);
    let bad5_tree = git_out(&bad5_work, &["write-tree"]);
    let bad5_bundle = tmp.child("d5.bundle");
    git(
        &bad5_work,
        &["bundle", "create", bad5_bundle.to_str().unwrap(), "HEAD"],
    );
    let repo5 = "https://example.invalid/depth5.git";
    server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-d5",
            repo5,
            Some(base64::encode(&fs::read(&bad5_bundle).unwrap())),
            None,
        ),
    );
    let mut req5 = RunStartRequest::new(
        "run-d5",
        repo5,
        &bad5_head,
        &bad5_tree,
        shell_argv("false"),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-d5".into()),
    );
    req5.version = RunVersion::V2;
    req5.submodules = Some(SubmoduleMode::Checkout);
    let res5 = run_and_wait(&server, &req5);
    match &res5.outcome {
        RunOutcome::Infrastructure { stage, reason } => {
            assert_eq!(*stage, RunStage::Preparing);
            assert!(reason.contains("nesting depth of 4"), "{reason}");
            assert!(reason.contains("n5"), "{reason}");
        }
        other => panic!("expected depth limit failure, got {other:?}"),
    }
}

#[test]
fn v1_refuses_submodules_and_unknown_wire_fields_fail_deserialization() {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct OlderDaemonStartSubset {
        schema: String,
        request_id: String,
    }

    // Simulates an older daemon's strict `deny_unknown_fields` parser refusing `"submodules"`.
    assert!(serde_json::from_str::<OlderDaemonStartSubset>(
        r#"{"schema":"barge.run-start/1","request_id":"r1","submodules":"checkout"}"#,
    )
    .is_err());

    let server = TestServer::start(true, 60, None);
    let mut start = serde_json::to_value(RunStartRequest::new(
        "v1-sub-refuse",
        "https://example.invalid/r.git",
        "0123456789abcdef0123456789abcdef01234567",
        "0123456789abcdef0123456789abcdef01234567",
        vec!["true".into()],
        BTreeMap::new(),
        10_000,
        0,
        RunOwner::Worktree("wt".into()),
    ))
    .unwrap();
    start["submodules"] = serde_json::json!("checkout");
    let (status, body) = server.post_json("/v1/runs/start", &start);
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("version 2"), "{body}");
}

#[test]
fn v2_submodules_duplicate_url_and_ancestor_repeat_do_not_deadlock() {
    let server = TestServer::start(true, 60, None);
    let tmp = TempDir::new("barged-submodules-dup").unwrap();

    // Shared repo with two distinct commits c1 and c2, plus a nested child referencing the same shared repo.
    let shared_work = tmp.child("shared-work");
    let shared_bare = tmp.child("shared.git");
    fs::create_dir_all(&shared_work).unwrap();
    git(&shared_work, &["init", "--quiet"]);
    git(&shared_work, &["config", "user.name", "Test"]);
    git(
        &shared_work,
        &["config", "user.email", "test@example.invalid"],
    );
    fs::write(shared_work.join("ver.txt"), "c1\n").unwrap();
    git(&shared_work, &["add", "."]);
    git(&shared_work, &["commit", "-m", "c1", "--quiet"]);
    let c1 = git_out(&shared_work, &["rev-parse", "HEAD"]);
    fs::write(shared_work.join("ver.txt"), "c2\n").unwrap();
    git(&shared_work, &["add", "."]);
    git(&shared_work, &["commit", "-m", "c2", "--quiet"]);
    let c2 = git_out(&shared_work, &["rev-parse", "HEAD"]);
    init_bare_mirror_from(&shared_work, &shared_bare);
    let shared_url = format!("file://{}", shared_bare.display());

    // Parent submodule (`outer.git`) that itself references `shared_url` at `c1`.
    let outer_work = tmp.child("outer-work");
    let outer_bare = tmp.child("outer.git");
    fs::create_dir_all(&outer_work).unwrap();
    git(&outer_work, &["init", "--quiet"]);
    git(&outer_work, &["config", "user.name", "Test"]);
    git(
        &outer_work,
        &["config", "user.email", "test@example.invalid"],
    );
    fs::write(outer_work.join("outer.txt"), "outer\n").unwrap();
    git(&outer_work, &["add", "."]);
    git(&outer_work, &["commit", "-m", "outer", "--quiet"]);
    git_file_sub(
        &outer_work,
        &["submodule", "add", "--quiet", &shared_url, "inner"],
    );
    git(
        &outer_work,
        &["update-index", "--cacheinfo", &format!("160000,{c1},inner")],
    );
    git(&outer_work, &["commit", "-m", "add inner", "--quiet"]);
    let outer_head = git_out(&outer_work, &["rev-parse", "HEAD"]);
    init_bare_mirror_from(&outer_work, &outer_bare);
    let outer_url = format!("file://{}", outer_bare.display());

    // Superproject links shared_url twice (vendor/a at c1, vendor/b at c2) AND outer -> inner -> shared_url at c1.
    let super_work = tmp.child("super-dup-work");
    fs::create_dir_all(&super_work).unwrap();
    git(&super_work, &["init", "--quiet"]);
    git(&super_work, &["config", "user.name", "Test"]);
    git(
        &super_work,
        &["config", "user.email", "test@example.invalid"],
    );
    fs::write(super_work.join("root.txt"), "root\n").unwrap();
    git(&super_work, &["add", "."]);
    git(&super_work, &["commit", "-m", "root", "--quiet"]);
    git_file_sub(
        &super_work,
        &["submodule", "add", "--quiet", &shared_url, "vendor/a"],
    );
    git_file_sub(
        &super_work,
        &["submodule", "add", "--quiet", &shared_url, "vendor/b"],
    );
    git_file_sub(
        &super_work,
        &["submodule", "add", "--quiet", &outer_url, "ext/outer"],
    );
    git(
        &super_work,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{c1},vendor/a"),
        ],
    );
    git(
        &super_work,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{c2},vendor/b"),
        ],
    );
    git(
        &super_work,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{outer_head},ext/outer"),
        ],
    );
    git(&super_work, &["commit", "-m", "subs", "--quiet"]);
    let super_head = git_out(&super_work, &["rev-parse", "HEAD"]);
    let super_tree = git_out(&super_work, &["write-tree"]);
    let bundle_path = tmp.child("dup.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let bundle = fs::read(&bundle_path).unwrap();

    let repo = "https://example.invalid/dup-sub.git";
    let (up_status, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new("seed-dup", repo, Some(base64::encode(&bundle)), None),
    );
    assert_eq!(up_status, 200);

    let mut req = RunStartRequest::new(
        "run-dup-sub",
        repo,
        &super_head,
        &super_tree,
        shell_argv(&format!(
            r#"
test "$(cat vendor/a/ver.txt)" = "c1"
test "$(cat vendor/b/ver.txt)" = "c2"
test "$(cat ext/outer/outer.txt)" = "outer"
test "$(cat ext/outer/inner/ver.txt)" = "c1"
test "$(git -C vendor/a rev-parse HEAD)" = "{c1}"
test "$(git -C vendor/b rev-parse HEAD)" = "{c2}"
test "$(git -C ext/outer/inner rev-parse HEAD)" = "{c1}"
"#
        )),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-dup".into()),
    );
    req.version = RunVersion::V2;
    req.submodules = Some(SubmoduleMode::Checkout);
    let result = run_and_wait(&server, &req);
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");

    // Also test direct ancestor URL repeat: a submodule pointing at the SAME normalized URL as super.
    let (self_sub_work, self_sub_bare, c_self) =
        build_sub_fixture(tmp.path(), "self-repeat", &[("s.txt", "ancestor\n")], &[]);
    let self_url = format!("file://{}", self_sub_bare.display());
    git_file_sub(
        &self_sub_work,
        &["submodule", "add", "--quiet", &self_url, "self_child"],
    );
    git(
        &self_sub_work,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{c_self},self_child"),
        ],
    );
    git(&self_sub_work, &["commit", "-m", "self repeat", "--quiet"]);
    let self_head = git_out(&self_sub_work, &["rev-parse", "HEAD"]);
    let self_tree = git_out(&self_sub_work, &["write-tree"]);
    let self_bundle_path = tmp.child("self.bundle");
    git(
        &self_sub_work,
        &[
            "bundle",
            "create",
            self_bundle_path.to_str().unwrap(),
            "HEAD",
        ],
    );
    let self_bundle = fs::read(&self_bundle_path).unwrap();
    let (up_self, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-self",
            &self_url,
            Some(base64::encode(&self_bundle)),
            None,
        ),
    );
    assert_eq!(up_self, 200);
    let mut req_self = RunStartRequest::new(
        "run-self-repeat",
        &self_url,
        &self_head,
        &self_tree,
        shell_argv(&format!(
            r#"
test "$(cat self_child/s.txt)" = "ancestor"
test "$(git -C self_child rev-parse HEAD)" = "{c_self}"
"#
        )),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-self".into()),
    );
    req_self.version = RunVersion::V2;
    req_self.submodules = Some(SubmoduleMode::Checkout);
    let res_self = run_and_wait(&server, &req_self);
    assert_eq!(
        res_self.outcome,
        RunOutcome::Exited { code: 0 },
        "{res_self:?}"
    );
}

#[test]
fn v1_runs_preserve_git_config_count_and_get_a_fresh_checkout() {
    let server = TestServer::start(true, 60, None);
    let fixture = GitFixture::new(&[("a.txt", "hello\n")]);
    let repo = "https://example.invalid/v1-unchanged.git";
    upload_bundle(&server, "seed-v1-unchanged", repo, &fixture);

    // First v1 run creates an untracked nested git repository in the slot checkout
    // and checks that GIT_CONFIG_COUNT has only the single rewrite pass (2 entries).
    let mut r1 = sleep_run("v1-check-1", repo, &fixture, 0, 15_000);
    r1.command = shell_argv(
        r#"
set -e
test "$GIT_CONFIG_COUNT" = "2"
test "$CARGO_NET_GIT_FETCH_WITH_CLI" = "true"
git init --quiet nested_untracked
printf 'keep\n' > nested_untracked/keep.txt
"#,
    );
    let res1 = run_and_wait(&server, &r1);
    assert_eq!(res1.outcome, RunOutcome::Exited { code: 0 }, "{res1:?}");

    // The warm slot keeps its build cache, but the next sync discards the
    // entire old checkout, including any Git metadata in nested repos.
    let mut r2 = sleep_run("v1-check-2", repo, &fixture, 0, 15_000);
    r2.command = shell_argv(
        r#"
set -e
test "$GIT_CONFIG_COUNT" = "2"
test ! -e nested_untracked
"#,
    );
    let res2 = run_and_wait(&server, &r2);
    assert_eq!(res2.outcome, RunOutcome::Exited { code: 0 }, "{res2:?}");
}

fn build_super_repo_with_subs(
    root: &Path,
    name: &str,
    submodules: &[(&str, &str, &str)],
) -> (String, String, Vec<u8>) {
    let work = root.join(format!("{name}-work"));
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet"]);
    git(&work, &["config", "user.name", "Test"]);
    git(&work, &["config", "user.email", "test@example.invalid"]);
    fs::write(work.join("root.txt"), format!("{name}\n")).unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "root", "--quiet"]);
    for &(url, path, commit) in submodules {
        git_file_sub(&work, &["submodule", "add", "--quiet", url, path]);
        git(
            &work,
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{commit},{path}"),
            ],
        );
    }
    git(&work, &["commit", "-m", "add submodules", "--quiet"]);
    let head = git_out(&work, &["rev-parse", "HEAD"]);
    let tree = git_out(&work, &["write-tree"]);
    let bundle_path = root.join(format!("{name}.bundle"));
    git(
        &work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let bundle = fs::read(&bundle_path).unwrap();
    (head, tree, bundle)
}

#[test]
fn v2_submodules_shared_mirror_contention_respects_budget_and_cancel() {
    let server = TestServer::start(true, 60, None);
    let tmp = TempDir::new("barged-submodules-contention").unwrap();

    // Secondary mirror fetched and held by Beta/Gamma BEFORE contending on `shared_url`,
    // proving held shared locks are dropped prior to polling Exclusive and re-acquired cleanly.
    let (other_work, other_bare, o1) =
        build_sub_fixture(tmp.path(), "other", &[("o.txt", "o1\n")], &[]);
    let other_url = format!("file://{}", other_bare.display());

    // Alpha needs the old commit. Beta and Gamma need its successor.
    let (shared_work, shared_bare, c1) =
        build_sub_fixture(tmp.path(), "shared", &[("ver.txt", "c1\n")], &[]);
    let shared_url = format!("file://{}", shared_bare.display());

    let (alpha_head, alpha_tree, alpha_bundle) =
        build_super_repo_with_subs(tmp.path(), "alpha", &[(&shared_url, "sub", &c1)]);
    let alpha_repo = "https://example.invalid/alpha-contention.git";
    let (up_alpha, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-alpha-contention",
            alpha_repo,
            Some(base64::encode(&alpha_bundle)),
            None,
        ),
    );
    assert_eq!(up_alpha, 200);

    fs::write(shared_work.join("ver.txt"), "c2\n").unwrap();
    git(&shared_work, &["add", "."]);
    git(&shared_work, &["commit", "-m", "c2", "--quiet"]);
    let c2 = git_out(&shared_work, &["rev-parse", "HEAD"]);
    let shared_branch = git_out(&shared_work, &["rev-parse", "--abbrev-ref", "HEAD"]);
    git(
        &shared_work,
        &[
            "push",
            "--quiet",
            shared_bare.to_str().unwrap(),
            &format!("HEAD:refs/heads/{shared_branch}"),
        ],
    );

    let (beta_head, beta_tree, beta_bundle) = build_super_repo_with_subs(
        tmp.path(),
        "beta",
        &[(&other_url, "other", &o1), (&shared_url, "sub", &c2)],
    );
    let beta_repo = "https://example.invalid/beta-contention.git";
    let (up_beta, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-beta-contention",
            beta_repo,
            Some(base64::encode(&beta_bundle)),
            None,
        ),
    );
    assert_eq!(up_beta, 200);

    fs::write(other_work.join("o.txt"), "o2\n").unwrap();
    git(&other_work, &["add", "."]);
    git(&other_work, &["commit", "-m", "o2", "--quiet"]);
    let o2 = git_out(&other_work, &["rev-parse", "HEAD"]);
    let other_branch = git_out(&other_work, &["rev-parse", "--abbrev-ref", "HEAD"]);
    git(
        &other_work,
        &[
            "push",
            "--quiet",
            other_bare.to_str().unwrap(),
            &format!("HEAD:refs/heads/{other_branch}"),
        ],
    );
    let (delta_head, delta_tree, delta_bundle) =
        build_super_repo_with_subs(tmp.path(), "delta", &[(&other_url, "other", &o2)]);
    let delta_repo = "https://example.invalid/delta-contention.git";
    let (up_delta, _) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-delta-contention",
            delta_repo,
            Some(base64::encode(&delta_bundle)),
            None,
        ),
    );
    assert_eq!(up_delta, 200);
    let release_marker = tmp.child("alpha.release");

    let mut alpha_req = RunStartRequest::new(
        "run-alpha-contention",
        alpha_repo,
        &alpha_head,
        &alpha_tree,
        shell_argv(&format!(
            r#"
echo alpha-ready
while [ ! -f "{release}" ]; do
    sleep 0.05
done
test "$(cat sub/ver.txt)" = "c1"
"#,
            release = release_marker.display(),
        )),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-alpha".into()),
    );
    alpha_req.version = RunVersion::V2;
    alpha_req.submodules = Some(SubmoduleMode::Checkout);
    let (alpha_start_status, alpha_start_body) = server.post_json("/v1/runs/start", &alpha_req);
    assert_eq!(alpha_start_status, 202, "{alpha_start_body}");

    // Alpha's command starts only after it has checked out c1 under a shared hold.
    let _alpha_stream = wait_for_stream_output(server.addr, "run-alpha-contention", "alpha-ready");

    // Expire Beta only once the real mirror hold has blocked its fetch.
    let mut beta_req = RunStartRequest::new(
        "run-beta-contention",
        beta_repo,
        &beta_head,
        &beta_tree,
        shell_argv("true"),
        BTreeMap::new(),
        2_000,
        1,
        RunOwner::Worktree("wt-beta".into()),
    );
    beta_req.version = RunVersion::V2;
    beta_req.submodules = Some(SubmoduleMode::Checkout);
    let waiting = server.clock.watch_wait(RunWait::Mirror);
    let (status, body) = server.post_json("/v1/runs/start", &beta_req);
    assert_eq!(status, 202, "{body}");
    waiting.recv().unwrap();
    let beta_result = server.expire_run(&beta_req.request_id, beta_req.budget_ms);
    assert_eq!(
        beta_result.outcome,
        RunOutcome::BudgetExpired,
        "{beta_result:?}"
    );
    assert!(!release_marker.exists());

    // Run Gamma on slot 2 with a long budget: cancelling while waiting on the mirror must win
    // immediately rather than hanging in blocking flock.
    let mut gamma_req = RunStartRequest::new(
        "run-gamma-contention",
        beta_repo,
        &beta_head,
        &beta_tree,
        shell_argv("true"),
        BTreeMap::new(),
        30_000,
        2,
        RunOwner::Worktree("wt-gamma".into()),
    );
    gamma_req.version = RunVersion::V2;
    gamma_req.submodules = Some(SubmoduleMode::Checkout);
    let waiting = server.clock.watch_wait(RunWait::Mirror);
    let (gamma_start_status, gamma_start_body) = server.post_json("/v1/runs/start", &gamma_req);
    assert_eq!(gamma_start_status, 202, "{gamma_start_body}");
    waiting.recv().unwrap();
    let (cancel_status, cancel_body) =
        server.request("POST", "/v1/runs/run-gamma-contention/cancel", None);
    assert_eq!(cancel_status, 200, "{cancel_body}");
    let gamma_result = server.wait_for_result("run-gamma-contention");
    assert_eq!(
        gamma_result.outcome,
        RunOutcome::Cancelled,
        "{gamma_result:?}"
    );
    assert!(!release_marker.exists());

    // Delta needs an exclusive hold on the other mirror. Its success while
    // Alpha is still running proves Beta and Gamma released their earlier holds.
    let mut delta_req = RunStartRequest::new(
        "run-delta-contention",
        delta_repo,
        &delta_head,
        &delta_tree,
        shell_argv(&format!(
            r#"
test "$(cat other/o.txt)" = "o2"
test "$(git -C other rev-parse HEAD)" = "{o2}"
"#
        )),
        BTreeMap::new(),
        15_000,
        3,
        RunOwner::Worktree("wt-delta".into()),
    );
    delta_req.version = RunVersion::V2;
    delta_req.submodules = Some(SubmoduleMode::Checkout);
    let delta_result = run_and_wait(&server, &delta_req);
    assert_eq!(
        delta_result.outcome,
        RunOutcome::Exited { code: 0 },
        "{delta_result:?}"
    );

    // Release Alpha and verify Alpha finishes 0, then retry Beta and verify both mirrors succeed.
    fs::write(&release_marker, b"go\n").unwrap();
    let alpha_result = server.wait_for_result("run-alpha-contention");
    assert_eq!(
        alpha_result.outcome,
        RunOutcome::Exited { code: 0 },
        "{alpha_result:?}"
    );

    let mut beta_retry_req = RunStartRequest::new(
        "run-beta-retry-contention",
        beta_repo,
        &beta_head,
        &beta_tree,
        shell_argv(&format!(
            r#"
test "$(cat other/o.txt)" = "o1"
test "$(cat sub/ver.txt)" = "c2"
test "$(git -C sub rev-parse HEAD)" = "{c2}"
"#
        )),
        BTreeMap::new(),
        30_000,
        1,
        RunOwner::Worktree("wt-beta".into()),
    );
    beta_retry_req.version = RunVersion::V2;
    beta_retry_req.submodules = Some(SubmoduleMode::Checkout);
    let beta_retry_result = run_and_wait(&server, &beta_retry_req);
    assert_eq!(
        beta_retry_result.outcome,
        RunOutcome::Exited { code: 0 },
        "{beta_retry_result:?}"
    );
}

#[test]
fn v2_submodules_cwd_resolves_inside_materialised_submodule_and_refuses_missing() {
    let server = TestServer::start(true, 60, None);
    let tmp = TempDir::new("barged-submodules-cwd").unwrap();

    let (_sub_work, sub_bare, c_sub) = build_sub_fixture(
        tmp.path(),
        "sub-cwd",
        &[("pkg/hello.txt", "from-sub\n")],
        &[],
    );
    let sub_url = format!("file://{}", sub_bare.display());

    let (head, tree, bundle) = build_super_repo_with_subs(
        tmp.path(),
        "super-sub-cwd",
        &[(&sub_url, "vendor/x", &c_sub)],
    );
    let repo = "https://example.invalid/super-sub-cwd.git";
    let (up_status, up_body) = server.post_json(
        "/v1/runs/upload",
        &RunUploadRequest::new(
            "seed-super-sub-cwd",
            repo,
            Some(base64::encode(&bundle)),
            None,
        ),
    );
    assert_eq!(up_status, 200, "{up_body}");

    let mut ok_req = RunStartRequest::new(
        "run-sub-cwd-ok",
        repo,
        &head,
        &tree,
        shell_argv(
            r#"
set -eu
test "$(cat hello.txt)" = "from-sub"
test "$(pwd -P)" = "$(cd "$BARGE_WORK_DIR/vendor/x/pkg" && pwd -P)"
test -f "$BARGE_WORK_DIR/prep.mark"
"#,
        ),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-sub-cwd".into()),
    );
    ok_req.version = RunVersion::V2;
    ok_req.submodules = Some(SubmoduleMode::Checkout);
    ok_req.cwd = Some("vendor/x/pkg".to_owned());
    ok_req.prepare = Some(shell_argv(
        r#"
set -eu
test "$(cat hello.txt)" = "from-sub"
test "$(pwd -P)" = "$(cd "$BARGE_WORK_DIR/vendor/x/pkg" && pwd -P)"
touch "$BARGE_WORK_DIR/prep.mark"
"#,
    ));
    let ok_result = run_and_wait(&server, &ok_req);
    assert_eq!(
        ok_result.outcome,
        RunOutcome::Exited { code: 0 },
        "{ok_result:?}"
    );

    let mut missing_req = RunStartRequest::new(
        "run-sub-cwd-missing",
        repo,
        &head,
        &tree,
        shell_argv("true"),
        BTreeMap::new(),
        30_000,
        0,
        RunOwner::Worktree("wt-sub-cwd".into()),
    );
    missing_req.version = RunVersion::V2;
    missing_req.submodules = Some(SubmoduleMode::Checkout);
    missing_req.cwd = Some("vendor/missing".to_owned());
    let missing_result = run_and_wait(&server, &missing_req);
    assert!(
        matches!(
            missing_result.outcome,
            RunOutcome::Infrastructure {
                stage: RunStage::Preparing,
                ref reason,
            } if reason.contains("cwd")
        ),
        "expected Preparing cwd failure after submodule materialisation, got {missing_result:?}"
    );
}

#[test]
fn a_long_log_is_streamed_whole_with_a_valid_response_signature() {
    let server = TestServer::start_with_auth(
        RunsConfig {
            enabled: true,
            mode: Some(RunMode::Workstation),
            volume: Some("Builds".to_owned()),
            ..RunsConfig::default()
        },
        None,
        Arc::new(NoPower),
        None,
        Some(&TEST_RUN_CLIENT_KEY),
    );
    let sign = |method: &str, path: &str, body: &[u8], nonce: &str| {
        let timestamp = (barged::SystemClock.now_unix_ms() / 1000).to_string();
        let signature =
            auth::sign(&TEST_RUN_CLIENT_KEY, method, path, &timestamp, nonce, body).unwrap();
        let mut stream = TcpStream::connect(server.addr).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n{}: {timestamp}\r\n{}: {nonce}\r\n{}: {signature}\r\n\r\n",
            body.len(),
            auth::TIMESTAMP,
            auth::NONCE,
            auth::SIGNATURE
        )
        .unwrap();
        stream.write_all(body).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        (response, signature)
    };
    let id = "run-long-log";
    let fixture = GitFixture::new(&[("a.txt", "long log")]);
    let upload = serde_json::to_vec(&RunUploadRequest::new(
        "long-log-seed",
        "long.git",
        Some(base64::encode(&fixture.bundle)),
        None,
    ))
    .unwrap();
    let have = serde_json::to_vec(&RunHaveRequest::new("long.git", Vec::new())).unwrap();
    sign("POST", "/v1/runs/have", &have, &"01".repeat(16));
    let (response, _) = sign("POST", "/v1/runs/upload", &upload, &"02".repeat(16));
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    let start = serde_json::to_vec(&RunStartRequest::new(
        id,
        "long.git",
        fixture.head.clone(),
        fixture.tree.clone(),
        vec!["seq".to_owned(), "1".to_owned(), "40000".to_owned()],
        BTreeMap::new(),
        60_000,
        0,
        owner(),
    ))
    .unwrap();
    let (response, _) = sign("POST", "/v1/runs/start", &start, &"03".repeat(16));
    assert!(response.starts_with("HTTP/1.1 202 "), "{response}");
    // The stream ends once the run has, and its log is then retained.
    sign(
        "GET",
        &format!("/v1/runs/{id}/stream"),
        b"",
        &"04".repeat(16),
    );

    let path = format!("/v1/runs/logs/{id}");
    let (response, signature) = sign("GET", &path, b"", &"05".repeat(16));
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let header = |name: &str| {
        head.lines()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")))
            .unwrap_or_else(|| panic!("no {name} in {head}"))
    };
    assert_eq!(header("Content-Length"), body.len().to_string());
    let expected = auth::ResponseMac::new(&TEST_RUN_CLIENT_KEY, &signature)
        .sign(200, "json/15", body.as_bytes())
        .unwrap();
    assert_eq!(header(auth::RESPONSE_SIGNATURE), expected);
    let document: RunLogResponse = serde_json::from_str(body).unwrap();
    let log = base64::decode(&document.content_base64).unwrap();
    assert!(log.len() > 200_000, "{}", log.len());
    assert_eq!(
        document.log.digest,
        format!("sha256:{}", auth::hex(&Sha256::digest(&log)))
    );
}
