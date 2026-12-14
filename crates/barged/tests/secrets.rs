//! End-to-end tests for sealed secret forwarding and on-demand Git credential
//! relay across `barge-machine` and `barged` (loopback only, no external network).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{
    Fallback, PlatformConstraint, Resolution, RunMode, RunOutcome, RunOwner, RunPhase, RunRequest,
    RunSource, RunVersion, SubmoduleMode,
};
use barge::testing::TempDir;
use barge::{Barge, FakeOs, ManualClock as BargeClock, VolumeRegistration};
use barge_machine::daemon::with_loopback_completion;
use barge_machine::{
    auth, base64, git_relay_seal_purpose, parse_public_key, run_remote, seal_json, DaemonClient,
    Machine, PowerActionKind, Registry, RelayedGitCredential, ResolvedSecret, RunEvent,
    RunGitCredentialRequest, RunStartRequest, RunStartResponse, RunStreamEvent, RunStreamEventKind,
    RunUploadRequest, SealContext, SecretPresentation, SEAL_PURPOSE_RUN_SECRETS,
};
use barged::config::RunIsolation;
use barged::runs::git_credentials::AuditLogger;
use barged::{
    Clock, Config, Daemon, HostEnv, IdleInhibitor, PeerError, PeerLookup, PeerNode, PowerBackend,
    PowerController, PowerTransition, RunManager, RunsConfig,
};
use zeroize::Zeroizing;

#[derive(Debug)]
struct FixedPeer(Option<PeerNode>);

impl PeerLookup for FixedPeer {
    fn identify(&self, _peer: SocketAddr) -> std::result::Result<PeerNode, PeerError> {
        self.0
            .clone()
            .ok_or_else(|| PeerError::new("peer not found"))
    }
}

#[derive(Debug)]
struct NoPower;

impl PowerBackend for NoPower {
    fn perform(&self, _action: PowerActionKind) -> barged::Result<Box<dyn PowerTransition>> {
        Err(barged::Error::new("no power in secret tests"))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> barged::Result<IdleInhibitor> {
        Ok(IdleInhibitor::new(()))
    }
}

#[derive(Debug)]
struct FixtureClock(Instant);

impl Clock for FixtureClock {
    fn now_unix_ms(&self) -> u64 {
        1_700_000_000_000
    }

    fn now_monotonic(&self) -> Instant {
        self.0
    }

    fn uses_realtime_run_watchdog(&self) -> bool {
        false
    }
}

const TEST_RUN_CLIENT_KEY: [u8; 32] = [0x39; 32];

struct SecretTestServer {
    addr: SocketAddr,
    machine_id: String,
    sealing_public_key: [u8; 32],
    audit_lines: Arc<Mutex<Vec<String>>>,
    running: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    _temp: TempDir,
}

impl SecretTestServer {
    fn start(mode: RunMode) -> Self {
        Self::start_with_path(
            mode,
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string()),
        )
    }

    fn start_with_path(mode: RunMode, path: String) -> Self {
        Self::start_with_options(mode, path, None)
    }

    fn start_with_options(mode: RunMode, path: String, git_https_rewrite: Option<bool>) -> Self {
        let temp = TempDir::new("barged-secrets-e2e").unwrap();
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

        let runs_cfg = RunsConfig {
            enabled: true,
            mode: Some(mode),
            volume: Some("Builds".to_string()),
            barge_state_dir: Some(barge_state),
            git_https_rewrite,
            isolation: RunIsolation::None,
            ..RunsConfig::default()
        };
        let key_file = temp.child("lan.key");
        auth::write_key(&key_file, &auth::hex(&TEST_RUN_CLIENT_KEY)).unwrap();
        let config_json = serde_json::json!({
            "listen": "127.0.0.1:0",
            "allowed_nodes": ["mac.tailnet.ts.net"],
            "key_file": key_file,
            "state_dir": state_dir,
            "runs": runs_cfg,
        });
        let config = Config::parse(&serde_json::to_vec(&config_json).unwrap()).unwrap();
        let clock = Arc::new(FixtureClock(Instant::now()));
        let controller = PowerController::new(Arc::new(NoPower), clock.clone());
        let daemon = Daemon::new(
            &config,
            controller.clone(),
            Arc::new(FixedPeer(Some(PeerNode::new("n1", "mac.tailnet.ts.net")))),
            Arc::new(barged::SystemClock),
        )
        .unwrap();
        let machine_id = daemon.state_store().machine_id().to_string();
        let sealing_public_key = daemon.state_store().sealing_key().public_key_bytes();

        let audit_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let audit_sink = Arc::clone(&audit_lines);
        let audit_logger: AuditLogger = Arc::new(move |line: &str| {
            audit_sink.lock().unwrap().push(line.to_string());
        });

        let host_home = temp.child("host-home");
        fs::create_dir_all(&host_home).unwrap();
        let host_env = HostEnv {
            home: host_home,
            path,
            user: "tester".to_string(),
            transient_units: false,
        };
        let run_manager = RunManager::new(&config.runs, "test-pc".to_string(), clock.clone())
            .with_barge(barge)
            .with_power(controller)
            .with_exec_helper(PathBuf::from(env!("CARGO_BIN_EXE_barged")))
            .with_state_dir(config.resolved_state_dir())
            .with_host_env(host_env)
            .with_sealing_key(
                machine_id.clone(),
                Arc::clone(daemon.state_store().sealing_key()),
            )
            .with_audit_log(audit_logger);
        let daemon = daemon.with_runs(Arc::new(run_manager));
        daemon.validate_startup().unwrap();

        let listener = daemon.bind().unwrap();
        let addr = listener.local_addr().unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&running);
        let thread = thread::spawn(move || {
            let _ = daemon.serve(listener, &flag);
        });
        Self {
            addr,
            machine_id,
            sealing_public_key,
            audit_lines,
            running,
            thread: Some(thread),
            _temp: temp,
        }
    }

    fn client(&self) -> DaemonClient {
        DaemonClient::at(format!("http://{}", self.addr))
    }

    fn post_json<T: serde::Serialize>(&self, path: &str, body: &T) -> (u16, String) {
        let encoded = serde_json::to_vec(body).unwrap();
        let mut stream = TcpStream::connect(self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            encoded.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.write_all(&encoded).unwrap();
        stream.flush().unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, body.to_string())
    }

    fn open_stream(&self, path: &str) -> (u16, BufReader<TcpStream>) {
        let mut stream = TcpStream::connect(self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        (status, reader)
    }

    fn read_next_chunked_event(reader: &mut BufReader<TcpStream>) -> Option<RunStreamEvent> {
        loop {
            let mut size_line = String::new();
            let n = reader.read_line(&mut size_line).ok()?;
            if n == 0 {
                return None;
            }
            let size = usize::from_str_radix(size_line.trim(), 16).ok()?;
            if size == 0 {
                return None;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk).ok()?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).ok()?;
            let text = String::from_utf8(chunk).ok()?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            return serde_json::from_str(trimmed).ok();
        }
    }
}

impl Drop for SecretTestServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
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
        let temp = TempDir::new("barged-secret-git").unwrap();
        let dir = temp.folder("repo").unwrap();
        git(&dir, &["init", "--quiet", "-b", "main"]);
        for (name, content) in files {
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "--quiet", "-m", "init"]);
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let tree = git(&dir, &["rev-parse", "HEAD^{tree}"]);
        let bundle_path = temp.child("repo.bundle");
        git(
            &dir,
            &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
        );
        let bundle = fs::read(bundle_path).unwrap();
        Self {
            _temp: temp,
            dir,
            head,
            tree,
            bundle,
        }
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn shell_argv(script: &str) -> Vec<String> {
    vec!["/bin/sh".into(), "-ec".into(), script.into()]
}

fn upload_fixture(server: &SecretTestServer, request_id: &str, repo: &str, fixture: &GitFixture) {
    let upload = RunUploadRequest::new(
        request_id,
        repo,
        Some(base64::encode(&fixture.bundle)),
        None,
    );
    let (status, body) = server.post_json("/v1/runs/upload", &upload);
    assert_eq!(status, 200, "upload failed: {body}");
}

#[test]
fn named_secrets_phase_scoping_file_cleanup_git_scope_and_redaction() {
    let server = SecretTestServer::start(RunMode::Managed);
    let fixture = GitFixture::new(&[("README.md", "hello\n")]);
    let repo = "https://github.com/inflatable-cookie/demo.git";

    let account = TempDir::new("barge-initiator-secrets").unwrap();
    let secret_file = account.child("my-secret.txt");
    let file_sentinel = "FILE_SENTINEL_ALPHA_991";
    let env_sentinel = "ENV_SENTINEL_BETA_882";
    let git_sentinel = "GIT_SENTINEL_GAMMA_773";
    fs::write(&secret_file, format!("{file_sentinel}\n")).unwrap();

    // Fake command script returning the git sentinel on stdout.
    let cmd_script = account.child("emit-git-secret.sh");
    fs::write(
        &cmd_script,
        format!("#!/bin/sh\nprintf '%s\\n' '{git_sentinel}'\n"),
    )
    .unwrap();
    fs::set_permissions(&cmd_script, fs::Permissions::from_mode(0o755)).unwrap();

    // Register remote machine & run target in initiator account.
    let registry = Registry::open(account.path()).unwrap();
    let machine = Machine::new_without_mac("bazzite", "127.0.0.1")
        .unwrap()
        .with_daemon_port(server.addr.port())
        .unwrap();
    registry.add(machine).unwrap();
    registry
        .pair("bazzite", &auth::hex(&TEST_RUN_CLIENT_KEY))
        .unwrap();
    fs::write(
        account.child("run-targets.json"),
        serde_json::json!({
            "remote": [{
                "machine": "bazzite",
                "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
                "max": 1,
                "git_relay": false
            }]
        })
        .to_string(),
    )
    .unwrap();

    // Configure all three presentation kinds (env, file, git) and source kinds (file, command).
    fs::write(
        account.child("secrets.json"),
        serde_json::json!({
            "secrets": {
                "api_env": {
                    "source": { "command": ["/bin/sh", "-c", format!("printf '{env_sentinel}'")] },
                    "machines": ["bazzite"],
                    "phases": ["prepare"],
                    "present": { "env": "MY_API_SECRET" }
                },
                "signing_file": {
                    "source": { "file": secret_file },
                    "machines": ["bazzite"],
                    "phases": ["prepare"],
                    "present": { "file": "SIGNING_KEY" }
                },
                "praxis_git": {
                    "source": { "command": [cmd_script] },
                    "machines": ["bazzite"],
                    "phases": ["prepare"],
                    "present": {
                        "git": {
                            "host": "github.com",
                            "paths": ["inflatable-cookie/praxis"]
                        }
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let barge = Barge::open_with(
        account.path(),
        Arc::new(FakeOs::new()),
        Arc::new(BargeClock::new(1_000)),
    )
    .unwrap();

    let mut request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        version: RunVersion::V2,
        prepare: Some(shell_argv(
            r#"
set -e
# 1. Env secret present in prepare; print raw and base64 to verify redaction.
test -n "$MY_API_SECRET"
printf 'env_raw=%s\n' "$MY_API_SECRET"
printf 'env_b64=%s\n' "$(printf '%s' "$MY_API_SECRET" | base64 | tr -d '\n')"

# 2. File secret present with 0600 mode; record its path in scratch so command phase can check cleanup.
test -f "$BARGE_SECRET_SIGNING_KEY_FILE"
printf '%s' "$BARGE_SECRET_SIGNING_KEY_FILE" > "$BARGE_SCRATCH_DIR/secret_file_path"
printf 'file_raw=%s\n' "$(cat "$BARGE_SECRET_SIGNING_KEY_FILE")"

# 3. Git credential helper answers for allowed repo and refuses unlisted repo.
allowed=$(printf 'protocol=https\nhost=github.com\npath=inflatable-cookie/praxis.git\n\n' | git credential fill)
printf 'git_allowed=%s\n' "$allowed"
if printf 'protocol=https\nhost=github.com\npath=inflatable-cookie/other.git\n\n' | git credential fill >/dev/null 2>&1; then
  echo "ERROR: unlisted repo should have been refused" >&2
  exit 1
fi
"#,
        )),
        command: shell_argv(
            r#"
set -e
# Prepare-only env secret must be absent in command phase.
test -z "${MY_API_SECRET:-}"
# Prepare-only file secret var and file on disk must both be gone.
test -z "${BARGE_SECRET_SIGNING_KEY_FILE:-}"
old_path="$(cat "$BARGE_SCRATCH_DIR/secret_file_path")"
test ! -e "$old_path"
# Prepare-only git credential helper must not be configured in command phase.
test -z "$(git config --env --get-all credential.helper 2>/dev/null || true)"
echo "command_phase_clean"
"#,
        ),
        cwd: None,
        command_offline: false,
        source: RunSource {
            repo: repo.to_string(),
            base: fixture.head.clone(),
            tree: fixture.tree.clone(),
            bundle: None,
            archive: None,
            patch: None,
        },
        env: BTreeMap::new(),
        env_place_defaults: BTreeMap::new(),
        budget: Duration::from_secs(20),
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner: RunOwner::Checkout(fixture.dir.clone()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        submodules: None,
        secrets: vec!["api_env".into(), "signing_file".into(), "praxis_git".into()],
    };

    let Resolution::Remote { lease, .. } = barge.run_resolve(&request, None, &mut |_| {}).unwrap()
    else {
        panic!("expected remote resolution");
    };
    let mut streamed = Vec::<u8>::new();
    let result = with_loopback_completion(server.addr, || {
        run_remote(&lease, &request, &mut |event| {
            if let RunEvent::Output { data, .. } = event {
                streamed.extend_from_slice(&data);
            }
        })
    })
    .unwrap();
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");

    // Verify streamed output, retained log, RunResult JSON, and audit log contain ZERO sentinel values!
    let streamed_text = String::from_utf8_lossy(&streamed);
    let retained_bytes =
        with_loopback_completion(server.addr, || registry.fetch_log(&result.log)).unwrap();
    let retained_text = String::from_utf8_lossy(&retained_bytes);
    let result_json = serde_json::to_string(&result).unwrap();
    let audit_joined = server.audit_lines.lock().unwrap().join("\n");

    let env_b64 = base64::encode(env_sentinel.as_bytes());
    for sentinel in [env_sentinel, file_sentinel, git_sentinel, env_b64.as_str()] {
        assert!(
            !streamed_text.contains(sentinel),
            "sentinel leaked in stream: {streamed_text}"
        );
        assert!(
            !retained_text.contains(sentinel),
            "sentinel leaked in log: {retained_text}"
        );
        assert!(
            !result_json.contains(sentinel),
            "sentinel leaked in result JSON"
        );
        assert!(
            !audit_joined.contains(sentinel),
            "sentinel leaked in audit log: {audit_joined}"
        );
    }
    assert!(
        streamed_text.contains("env_raw=[secret:api_env]"),
        "{streamed_text}"
    );
    assert!(
        streamed_text.contains("env_b64=[secret:api_env]"),
        "{streamed_text}"
    );
    assert!(
        streamed_text.contains("file_raw=[secret:signing_file]"),
        "{streamed_text}"
    );
    assert!(
        streamed_text.contains("[secret:praxis_git]"),
        "{streamed_text}"
    );
    assert!(
        streamed_text.contains("command_phase_clean"),
        "{streamed_text}"
    );
    assert!(
        audit_joined.contains("secret=praxis_git") && audit_joined.contains("decision=allowed"),
        "{audit_joined}"
    );
    assert!(audit_joined.contains("decision=refused"), "{audit_joined}");

    // Unknown or unauthorised secret fails before sync!
    request.secrets = vec!["unknown_secret".into()];
    let err = run_remote(&lease, &request, &mut |_| {}).unwrap_err();
    assert_eq!(err.kind(), barge_machine::ErrorKind::Refused);
    assert!(err.message().contains("not configured"), "{err}");
}

#[test]
fn sealed_secret_tampered_replayed_and_wrong_run_payloads_are_refused() {
    let server = SecretTestServer::start(RunMode::Managed);
    let fixture = GitFixture::new(&[("README.md", "hi\n")]);
    let repo = "https://github.com/inflatable-cookie/seal-test.git";
    upload_fixture(&server, "run-seal-1", repo, &fixture);
    upload_fixture(&server, "run-seal-2", repo, &fixture);

    let secret = vec![ResolvedSecret {
        name: "tok".into(),
        phases: vec![RunPhase::Prepare],
        present: SecretPresentation::Env("TOK".into()),
        value: Zeroizing::new("SEAL_SENTINEL_123".into()),
    }];

    let mut req1 = RunStartRequest::new(
        "run-seal-1",
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv("true"),
        BTreeMap::new(),
        10_000,
        0,
        RunOwner::Worktree("wt-1".into()),
    );
    req1.version = RunVersion::V2;
    let digest1 = req1.request_digest();
    let ctx1 = SealContext {
        purpose: SEAL_PURPOSE_RUN_SECRETS,
        run_id: &req1.request_id,
        machine_id: &server.machine_id,
        request_digest: &digest1,
    };
    let sealed = seal_json(&server.sealing_public_key, &ctx1, &secret).unwrap();

    // 1. Tampered ciphertext is refused.
    let mut tampered_req = req1.clone();
    let mut tampered = sealed.clone();
    let mut ct = base64::decode(&tampered.ciphertext_base64).unwrap();
    ct[0] ^= 0xff;
    tampered.ciphertext_base64 = base64::encode(&ct);
    tampered_req.sealed_secrets = Some(tampered);
    let (status, body) = server.post_json("/v1/runs/start", &tampered_req);
    assert_eq!(status, 400, "{body}");
    assert!(!body.contains("SEAL_SENTINEL_123"));

    // 2. Wrong run ID binding is refused.
    let mut req2 = req1.clone();
    req2.request_id = "run-seal-2".into();
    req2.sealed_secrets = Some(sealed.clone());
    let (status, body) = server.post_json("/v1/runs/start", &req2);
    assert_eq!(status, 400, "{body}");

    // 3. Valid request succeeds once.
    req1.sealed_secrets = Some(sealed.clone());
    let (status, body) = server.post_json("/v1/runs/start", &req1);
    assert_eq!(status, 202, "{body}");

    // 4. Replaying the exact same sealed payload is refused (409).
    let (status, body) = server.post_json("/v1/runs/start", &req1);
    assert_eq!(status, 409, "{body}");
}

#[test]
fn git_credential_relay_on_demand_sealing_audit_and_disconnect_fast_fail() {
    let server = SecretTestServer::start(RunMode::Managed);
    let state = server.client().state_with_runs().unwrap();
    assert_eq!(state.mode, Some(RunMode::Managed));
    let advertised_pub = parse_public_key(state.sealing_public_key.as_deref().unwrap()).unwrap();
    assert_eq!(advertised_pub, server.sealing_public_key);

    let fixture = GitFixture::new(&[("README.md", "relay\n")]);
    let repo = "https://github.com/inflatable-cookie/relay-test.git";

    // Start Git only after the client has attached its stream. The relay
    // deliberately refuses requests from runs without a connected initiator.
    let gate_path = server._temp.child("relay-gate");
    assert!(Command::new("mkfifo")
        .arg(&gate_path)
        .status()
        .unwrap()
        .success());
    let mut gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&gate_path)
        .unwrap();
    let relay_env = BTreeMap::from([(
        "RELAY_TEST_GATE".to_string(),
        gate_path.to_string_lossy().into_owned(),
    )]);

    // --- Part A: Full on-demand relay in prepare, absent in command ---
    upload_fixture(&server, "relay-1", repo, &fixture);
    let mut req = RunStartRequest::new(
        "relay-1",
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv(
            r#"
test -z "$(git config --env --get-all credential.helper 2>/dev/null || true)"
echo "cmd_no_relay"
"#,
        ),
        relay_env.clone(),
        15_000,
        0,
        RunOwner::Worktree("wt-relay-1".into()),
    );
    req.version = RunVersion::V2;
    req.git_relay_phases = vec![RunPhase::Prepare];
    req.prepare = Some(shell_argv(
        r#"
read -r ready < "$RELAY_TEST_GATE"
out=$(printf 'protocol=https\nhost=github.com\npath=inflatable-cookie/praxis.git\n\n' | git credential fill)
printf 'got=%s\n' "$out"
"#,
    ));
    let digest = req.request_digest();
    let (status, body) = server.post_json("/v1/runs/start", &req);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();

    let (stream_status, mut reader) = server.open_stream(&started.stream_path);
    assert_eq!(stream_status, 200);
    gate.write_all(b"ready\n").unwrap();

    let relay_sentinel = "RELAY_PASS_SENTINEL_555";
    let mut saw_relay_req = false;
    let mut output = Vec::<u8>::new();
    let mut finished = None;
    while let Some(ev) = SecretTestServer::read_next_chunked_event(&mut reader) {
        match ev.event {
            RunStreamEventKind::GitCredentialRequest {
                credential_id,
                phase,
                protocol,
                host,
                path,
            } => {
                saw_relay_req = true;
                assert_eq!(phase, RunPhase::Prepare);
                assert_eq!(protocol, "https");
                assert_eq!(host, "github.com");
                assert_eq!(path.as_deref(), Some("inflatable-cookie/praxis.git"));

                let purpose = git_relay_seal_purpose(&credential_id);
                let ctx = SealContext {
                    purpose: &purpose,
                    run_id: "relay-1",
                    machine_id: &server.machine_id,
                    request_digest: &digest,
                };
                let cred = RelayedGitCredential {
                    username: Zeroizing::new("x-access-token".into()),
                    password: Zeroizing::new(relay_sentinel.into()),
                };
                let sealed = seal_json(&server.sealing_public_key, &ctx, &cred).unwrap();
                let answer = RunGitCredentialRequest::allow(&credential_id, sealed.clone());
                let (ans_status, ans_body) =
                    server.post_json("/v1/runs/relay-1/git-credential", &answer);
                assert_eq!(ans_status, 200, "{ans_body}");

                // Replaying the same sealed relay answer must be refused.
                let (replay_status, _) =
                    server.post_json("/v1/runs/relay-1/git-credential", &answer);
                assert_eq!(replay_status, 409);
            }
            RunStreamEventKind::Output { data_base64, .. } => {
                output.extend_from_slice(&base64::decode(&data_base64).unwrap());
            }
            RunStreamEventKind::Finished { result } => {
                finished = Some(*result);
                break;
            }
            RunStreamEventKind::Stage { .. } => {}
            RunStreamEventKind::Unknown => {}
        }
    }
    assert!(
        saw_relay_req,
        "expected on-demand GitCredentialRequest, got {finished:?} with audit {:?}",
        server.audit_lines.lock().unwrap()
    );
    let finished = finished.expect("Finished event");
    assert_eq!(
        finished.outcome,
        RunOutcome::Exited { code: 0 },
        "{finished:?}"
    );
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("[secret:git-relay]"), "{text}");
    assert!(text.contains("cmd_no_relay"), "{text}");
    assert!(
        !text.contains(relay_sentinel),
        "relayed password leaked: {text}"
    );
    let audit = server.audit_lines.lock().unwrap().join("\n");
    assert!(
        audit.contains("git credential relay") && audit.contains("decision=allowed"),
        "{audit}"
    );
    assert!(
        !audit.contains(relay_sentinel),
        "relayed password leaked in audit: {audit}"
    );

    // --- Part B: On-demand only (no git request => zero GitCredentialRequest events) ---
    upload_fixture(&server, "relay-idle", repo, &fixture);
    let mut idle_req = RunStartRequest::new(
        "relay-idle",
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv("echo done"),
        BTreeMap::new(),
        10_000,
        0,
        RunOwner::Worktree("wt-relay-idle".into()),
    );
    idle_req.version = RunVersion::V2;
    idle_req.git_relay_phases = vec![RunPhase::Prepare];
    idle_req.prepare = Some(shell_argv("echo no-git-needed"));
    let (status, body) = server.post_json("/v1/runs/start", &idle_req);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (_, mut reader) = server.open_stream(&started.stream_path);
    let mut relay_events = 0;
    while let Some(ev) = SecretTestServer::read_next_chunked_event(&mut reader) {
        if matches!(ev.event, RunStreamEventKind::GitCredentialRequest { .. }) {
            relay_events += 1;
        }
        if matches!(ev.event, RunStreamEventKind::Finished { .. }) {
            break;
        }
    }
    assert_eq!(
        relay_events, 0,
        "no credential request should be emitted when git never asks"
    );

    // --- Part C: Initiator disconnects => fail fast (well under 30s relay timeout) ---
    upload_fixture(&server, "relay-disc", repo, &fixture);
    let mut disc_req = RunStartRequest::new(
        "relay-disc",
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv("true"),
        relay_env,
        15_000,
        0,
        RunOwner::Worktree("wt-relay-disc".into()),
    );
    disc_req.version = RunVersion::V2;
    disc_req.git_relay_phases = vec![RunPhase::Prepare];
    disc_req.prepare = Some(shell_argv(
        r#"read -r ready < "$RELAY_TEST_GATE"
printf 'protocol=https\nhost=github.com\npath=org/repo.git\n\n' | git credential fill"#,
    ));
    let t0 = Instant::now();
    let (status, body) = server.post_json("/v1/runs/start", &disc_req);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (_, mut reader) = server.open_stream(&started.stream_path);
    gate.write_all(b"ready\n").unwrap();
    // Disconnect only after the daemon has requested a credential.
    assert!(
        std::iter::from_fn(|| SecretTestServer::read_next_chunked_event(&mut reader))
            .any(|event| matches!(event.event, RunStreamEventKind::GitCredentialRequest { .. }))
    );
    drop(reader);
    // Wait briefly for the run to finish cleanly and quickly.
    let mut done = false;
    for _ in 0..50 {
        if server.client().state_with_runs().is_ok() {
            let (res_status, _) = {
                let mut s = TcpStream::connect(server.addr).unwrap();
                s.write_all(
                    b"GET /v1/runs/relay-disc/result HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
                let mut buf = String::new();
                s.read_to_string(&mut buf).unwrap();
                let code: u16 = buf
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse()
                    .unwrap();
                (code, buf)
            };
            if res_status == 200 {
                done = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        done,
        "run should finish promptly after initiator disconnects"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "disconnect should fail fast, took {:?}",
        t0.elapsed()
    );
}

#[test]
fn podman_mounts_secret_dir_and_env_only_for_granted_phase() {
    let env_dir = TempDir::new("barged-secret-podman").unwrap();
    let bin_dir = env_dir.child("bin");
    let home = env_dir.child("home");
    let argv_log = env_dir.child("podman-argv.log");
    let env_log = env_dir.child("podman-env.log");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&home).unwrap();

    // Fake podman that records every invocation's argv and writes exit 0 to status file.
    let podman = bin_dir.join("podman");
    fs::write(
        &podman,
        format!(
            r#"#!/bin/sh
if [ "$1" = "image" ] && [ "$2" = "exists" ]; then exit 0; fi
if [ "$1" = "image" ] && [ "$2" = "inspect" ]; then echo "sha256:fakeimg"; exit 0; fi
if [ "$1" = "ps" ]; then exit 0; fi
if [ "$1" = "rm" ] || [ "$1" = "stop" ] || [ "$1" = "kill" ]; then exit 0; fi
for a in "$@"; do printf '%s\n' "$a" >> "{log}"; done
printf '%s\n' "---END-RUN---" >> "{log}"
status_src=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--volume" ]; then
    case "$2" in
      *:/.barge-status) status_src="${{2%%:/.barge-status}}" ;;
    esac
    shift 2
  elif [ "$1" = "--env-file" ]; then
    cat "$2" >> "{env_log}"
    printf '%s\n' "---END-ENV---" >> "{env_log}"
    shift 2
  elif [ "$1" = "--" ]; then
    shift
    break
  else
    shift
  fi
done
if [ -n "$status_src" ]; then
  printf 'exit 0\n' > "$status_src"
fi
exit 0
"#,
            log = argv_log.display(),
            env_log = env_log.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o755)).unwrap();

    let temp = TempDir::new("barged-secret-podman-srv").unwrap();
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

    let runs_cfg = RunsConfig {
        enabled: true,
        mode: Some(RunMode::Managed),
        volume: Some("Builds".to_string()),
        barge_state_dir: Some(barge_state),
        image: Some("localhost/barge-run:test".to_string()),
        isolation: RunIsolation::None,
        ..RunsConfig::default()
    };
    let config_json = serde_json::json!({
        "listen": "127.0.0.1:0",
        "allowed_nodes": ["mac.tailnet.ts.net"],
        "state_dir": state_dir,
        "runs": runs_cfg,
    });
    let config = Config::parse(&serde_json::to_vec(&config_json).unwrap()).unwrap();
    let clock = Arc::new(FixtureClock(Instant::now()));
    let controller = PowerController::new(Arc::new(NoPower), clock.clone());
    let daemon = Daemon::new(
        &config,
        controller.clone(),
        Arc::new(FixedPeer(Some(PeerNode::new("n1", "mac.tailnet.ts.net")))),
        clock.clone(),
    )
    .unwrap();
    let machine_id = daemon.state_store().machine_id().to_string();
    let sealing_public_key = daemon.state_store().sealing_key().public_key_bytes();
    let run_manager = RunManager::new(&config.runs, "test-pc".to_string(), clock.clone())
        .with_barge(barge)
        .with_power(controller)
        .with_exec_helper(PathBuf::from(env!("CARGO_BIN_EXE_barged")))
        .with_state_dir(config.resolved_state_dir())
        .with_host_env(HostEnv {
            home,
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".to_string(),
            transient_units: false,
        })
        .with_sealing_key(
            machine_id.clone(),
            Arc::clone(daemon.state_store().sealing_key()),
        );
    let daemon = daemon.with_runs(Arc::new(run_manager));
    daemon.validate_startup().unwrap();
    let listener = daemon.bind().unwrap();
    let addr = listener.local_addr().unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&running);
    let handle = thread::spawn(move || {
        let _ = daemon.serve(listener, &flag);
    });
    let server = SecretTestServer {
        addr,
        machine_id,
        sealing_public_key,
        audit_lines: Arc::new(Mutex::new(Vec::new())),
        running,
        thread: Some(handle),
        _temp: temp,
    };

    let fixture = GitFixture::new(&[("README.md", "podman\n")]);
    let repo = "https://github.com/inflatable-cookie/podman-secrets.git";
    upload_fixture(&server, "podman-sec-1", repo, &fixture);

    let secrets = vec![
        ResolvedSecret {
            name: "prep_env".into(),
            phases: vec![RunPhase::Prepare],
            present: SecretPresentation::Env("PREP_ONLY_ENV".into()),
            value: Zeroizing::new("PODMAN_ENV_SENTINEL".into()),
        },
        ResolvedSecret {
            name: "prep_file".into(),
            phases: vec![RunPhase::Prepare],
            present: SecretPresentation::File("PREP_FILE".into()),
            value: Zeroizing::new("PODMAN_FILE_SENTINEL".into()),
        },
    ];
    let mut req = RunStartRequest::new(
        "podman-sec-1",
        repo,
        &fixture.head,
        &fixture.tree,
        vec!["/bin/true".into()],
        BTreeMap::new(),
        10_000,
        0,
        RunOwner::Worktree("wt-podman-sec".into()),
    );
    req.version = RunVersion::V2;
    req.prepare = Some(vec!["/bin/true".into()]);
    let digest = req.request_digest();
    let ctx = SealContext {
        purpose: SEAL_PURPOSE_RUN_SECRETS,
        run_id: &req.request_id,
        machine_id: &server.machine_id,
        request_digest: &digest,
    };
    req.sealed_secrets = Some(seal_json(&server.sealing_public_key, &ctx, &secrets).unwrap());

    let (status, body) = server.post_json("/v1/runs/start", &req);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (_, mut reader) = server.open_stream(&started.stream_path);
    let mut finished = None;
    while let Some(ev) = SecretTestServer::read_next_chunked_event(&mut reader) {
        if let RunStreamEventKind::Finished { result } = ev.event {
            finished = Some(*result);
            break;
        }
    }
    assert_eq!(finished.unwrap().outcome, RunOutcome::Exited { code: 0 });

    let argv = fs::read_to_string(argv_log).unwrap();
    let phases: Vec<&str> = argv.split_terminator("---END-RUN---\n").collect();
    let [prepare, command] = phases.as_slice() else {
        panic!("expected 2 podman phases, got {argv}");
    };
    assert!(!argv.contains("PODMAN_ENV_SENTINEL"), "{argv}");
    assert!(!argv.contains("BARGE_SECRET_PREP_FILE_FILE="), "{argv}");
    assert!(prepare.contains("barge-sec-"), "{prepare}");

    let envs = fs::read_to_string(env_log).unwrap();
    let phases: Vec<&str> = envs.split_terminator("---END-ENV---\n").collect();
    let [prepare_env, command_env] = phases.as_slice() else {
        panic!("expected 2 podman env files");
    };
    assert!(prepare_env.contains("PREP_ONLY_ENV=PODMAN_ENV_SENTINEL"));
    assert!(prepare_env.contains("BARGE_SECRET_PREP_FILE_FILE="));
    assert!(!command_env.contains("PREP_ONLY_ENV"));
    assert!(!command_env.contains("BARGE_SECRET_PREP_FILE_FILE"));
    assert!(
        !command.contains("barge-sec-"),
        "secrets dir mounted in command container: {command}"
    );
}

#[test]
fn ssh_url_rewrites_apply_only_to_allowed_hosts_and_fetch_ssh_submodules_through_relay() {
    let setup_tmp = TempDir::new("barged-ssh-relay-sub").unwrap();
    let bin_dir = setup_tmp.child("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let real_git_out = Command::new("which").arg("git").output().unwrap();
    assert!(real_git_out.status.success());
    let real_git = String::from_utf8_lossy(&real_git_out.stdout)
        .trim()
        .to_owned();

    // Bare private submodule repo and superproject referencing it via `ssh://git@git.internal.example/...`.
    let sub_work = setup_tmp.child("priv-sub-work");
    let sub_bare = setup_tmp.child("priv-sub.git");
    fs::create_dir_all(&sub_work).unwrap();
    git(&sub_work, &["init", "--quiet"]);
    git(&sub_work, &["config", "user.name", "Test"]);
    git(&sub_work, &["config", "user.email", "test@example.invalid"]);
    fs::write(sub_work.join("secret.txt"), "private-submodule-ok\n").unwrap();
    git(&sub_work, &["add", "."]);
    git(&sub_work, &["commit", "-m", "sub", "--quiet"]);
    let sub_head = git(&sub_work, &["rev-parse", "HEAD"]);
    let clone_out = Command::new(&real_git)
        .args([
            "clone",
            "--bare",
            "--quiet",
            sub_work.to_str().unwrap(),
            sub_bare.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(clone_out.status.success());

    let super_work = setup_tmp.child("super-work");
    fs::create_dir_all(&super_work).unwrap();
    git(&super_work, &["init", "--quiet"]);
    git(&super_work, &["config", "user.name", "Test"]);
    git(
        &super_work,
        &["config", "user.email", "test@example.invalid"],
    );
    fs::write(super_work.join("app.txt"), "super\n").unwrap();
    git(&super_work, &["add", "."]);
    git(&super_work, &["commit", "-m", "init", "--quiet"]);
    let sub_add = Command::new(&real_git)
        .arg("-C")
        .arg(&super_work)
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &format!("file://{}", sub_bare.display()),
            "vendor/priv",
        ])
        .output()
        .unwrap();
    assert!(
        sub_add.status.success(),
        "{}",
        String::from_utf8_lossy(&sub_add.stderr)
    );
    git(
        &super_work,
        &[
            "config",
            "--file",
            ".gitmodules",
            "submodule.vendor/priv.url",
            "ssh://git@git.internal.example/org/priv-sub.git",
        ],
    );
    git(&super_work, &["add", ".gitmodules"]);
    git(
        &super_work,
        &["commit", "-m", "ssh submodule url", "--quiet"],
    );
    let super_head = git(&super_work, &["rev-parse", "HEAD"]);
    let super_tree = git(&super_work, &["write-tree"]);
    let bundle_path = setup_tmp.child("super.bundle");
    git(
        &super_work,
        &["bundle", "create", bundle_path.to_str().unwrap(), "HEAD"],
    );
    let bundle = fs::read(&bundle_path).unwrap();
    let fixture = GitFixture {
        _temp: TempDir::new("ssh-sub-stub").unwrap(),
        dir: super_work,
        head: super_head,
        tree: super_tree,
        bundle,
    };

    let relay_log = setup_tmp.child("relay-wrapper.log");
    let git_wrapper = bin_dir.join("git");
    let ssh_sentinel = "SSH_RELAY_TOKEN_987";
    // Intercept only `git ... fetch ... ssh://git@git.internal.example/...` so we:
    // 1. Resolve the rewritten HTTPS URL via real Git `ls-remote --get-url` (honouring GIT_CONFIG_*);
    // 2. Request credentials over the real barged credential relay (`git credential fill`);
    // 3. Verify the relayed password without printing it; and
    // 4. Fetch from the local bare fixture so barged packs/checks out the real submodule commit.
    fs::write(
        &git_wrapper,
        format!(
            r#"#!/bin/sh
set -eu
REAL_GIT="{real_git}"
TARGET_URL="ssh://git@git.internal.example/org/priv-sub.git"
LOCAL_BARE="file://{sub_bare}"
RELAY_LOG="{relay_log}"
EXPECTED_PASS="{ssh_sentinel}"

has_target=""
is_fetch=""
prev=""
git_dir=""
for arg in "$@"; do
  if [ "$prev" = "--git-dir" ]; then
    git_dir="$arg"
  fi
  if [ "$arg" = "fetch" ]; then
    is_fetch="1"
  fi
  if [ "$arg" = "$TARGET_URL" ]; then
    has_target="1"
  fi
  prev="$arg"
done

if [ -n "$is_fetch" ] && [ -n "$has_target" ]; then
  rewritten="$("$REAL_GIT" ls-remote --get-url "$TARGET_URL")"
  printf "rewritten=%s\n" "$rewritten" >> "$RELAY_LOG"
  case "$rewritten" in
    https://git.internal.example/*) ;;
    *)
      echo "expected https rewrite, got: $rewritten" >&2
      exit 1
      ;;
  esac
  filled="$(printf "url=%s\n\n" "$rewritten" | "$REAL_GIT" credential fill)"
  case "$filled" in
    *"password=$EXPECTED_PASS"*)
      printf "relay_ok\n" >> "$RELAY_LOG"
      ;;
    *)
      echo "credential relay did not return expected password" >&2
      exit 1
      ;;
  esac
  exec "$REAL_GIT" --git-dir "$git_dir" -c protocol.file.allow=always fetch --quiet --no-tags --depth 1 "$LOCAL_BARE" "{sub_head}"
fi
exec "$REAL_GIT" "$@"
"#,
            sub_bare = sub_bare.display(),
            relay_log = relay_log.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&git_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let host_path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string())
    );
    let server = SecretTestServer::start_with_path(RunMode::Managed, host_path);
    let repo = "ssh://git@git.internal.example/org/app.git";
    let run_id = "ssh-relay-sub-1";
    upload_fixture(&server, run_id, repo, &fixture);

    let mut req = RunStartRequest::new(
        run_id,
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv(
            r#"
test "$(cat vendor/priv/secret.txt)" = "private-submodule-ok"
# Command phase (not in git_relay_phases) must not carry relay-only host rewrites.
test "$(git ls-remote --get-url ssh://git@git.internal.example/org/dep.git)" = "ssh://git@git.internal.example/org/dep.git"
"#,
        ),
        BTreeMap::new(),
        20_000,
        0,
        RunOwner::Worktree("wt-ssh-relay".into()),
    );
    req.version = RunVersion::V2;
    req.submodules = Some(SubmoduleMode::Checkout);
    req.git_relay_phases = vec![RunPhase::Prepare];
    req.git_relay_hosts = vec!["git.internal.example".into(), "github.com".into()];
    req.prepare = Some(shell_argv(
        r#"
test "$(git ls-remote --get-url ssh://git@git.internal.example/org/dep.git)" = "https://git.internal.example/org/dep.git"
test "$(git ls-remote --get-url git@git.internal.example:org/dep.git)" = "https://git.internal.example/org/dep.git"
test "$(git ls-remote --get-url ssh://git@github.com/org/dep.git)" = "https://github.com/org/dep.git"
test "$(git ls-remote --get-url git@github.com:org/dep.git)" = "https://github.com/org/dep.git"
test "$(git ls-remote --get-url ssh://git@evil.example/org/dep.git)" = "ssh://git@evil.example/org/dep.git"
test "$(git ls-remote --get-url git@evil.example:org/dep.git)" = "git@evil.example:org/dep.git"
"#,
    ));
    let digest = req.request_digest();

    let (status, body) = server.post_json("/v1/runs/start", &req);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (_, mut reader) = server.open_stream(&started.stream_path);
    let mut finished = None;
    let mut seen_relay_hosts = Vec::new();
    while let Some(ev) = SecretTestServer::read_next_chunked_event(&mut reader) {
        match ev.event {
            RunStreamEventKind::GitCredentialRequest {
                credential_id,
                phase,
                protocol,
                host,
                ..
            } => {
                assert_eq!(phase, RunPhase::Prepare);
                assert_eq!(protocol, "https");
                seen_relay_hosts.push(host.clone());
                let purpose = git_relay_seal_purpose(&credential_id);
                let ctx = SealContext {
                    purpose: &purpose,
                    run_id,
                    machine_id: &server.machine_id,
                    request_digest: &digest,
                };
                let cred = RelayedGitCredential {
                    username: Zeroizing::new("x-access-token".into()),
                    password: Zeroizing::new(ssh_sentinel.into()),
                };
                let sealed = seal_json(&server.sealing_public_key, &ctx, &cred).unwrap();
                let (cstatus, cbody) = server.post_json(
                    &format!("/v1/runs/{run_id}/git-credential"),
                    &RunGitCredentialRequest {
                        schema: barge_machine::RUN_GIT_CREDENTIAL_REQUEST_SCHEMA.to_owned(),
                        credential_id,
                        sealed: Some(sealed),
                        refused_reason: None,
                    },
                );
                assert_eq!(cstatus, 200, "{cbody}");
            }
            RunStreamEventKind::Finished { result } => {
                finished = Some(*result);
                break;
            }
            _ => {}
        }
    }
    let result = finished.expect("Finished event");
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 }, "{result:?}");
    assert_eq!(seen_relay_hosts, vec!["git.internal.example".to_string()]);

    let wrapper_log = fs::read_to_string(&relay_log).unwrap();
    assert!(
        wrapper_log.contains("rewritten=https://git.internal.example/org/priv-sub.git"),
        "{wrapper_log}"
    );
    assert!(wrapper_log.contains("relay_ok"), "{wrapper_log}");

    let audit = server.audit_lines.lock().unwrap().join("\n");
    assert!(
        audit.contains("host=git.internal.example") && audit.contains("decision=allowed"),
        "{audit}"
    );
    assert!(!audit.contains(ssh_sentinel), "{audit}");
}

#[test]
fn workstation_relay_enabled_rewrites_only_relay_hosts_and_explicit_false_disables_all() {
    let fixture = GitFixture::new(&[("README.md", "ws-relay\n")]);
    let repo = "ssh://git@git.internal.example/org/app.git";

    // Workstation with `git_https_rewrite` unset: relay-enabled phases rewrite
    // only the relay hosts, leaving other hosts (like `github.com`) and
    // non-relay phases untouched.
    let server_default = SecretTestServer::start(RunMode::Workstation);
    let run_id = "ws-relay-unset-1";
    upload_fixture(&server_default, run_id, repo, &fixture);
    let mut req = RunStartRequest::new(
        run_id,
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv(
            r#"
test "${GIT_CONFIG_COUNT-unset}" = "unset"
test "$(git ls-remote --get-url ssh://git@git.internal.example/org/dep.git)" = "ssh://git@git.internal.example/org/dep.git"
test "$(git ls-remote --get-url ssh://git@github.com/org/dep.git)" = "ssh://git@github.com/org/dep.git"
"#,
        ),
        BTreeMap::new(),
        20_000,
        0,
        RunOwner::Worktree("wt-ws-relay".into()),
    );
    req.version = RunVersion::V2;
    req.git_relay_phases = vec![RunPhase::Prepare];
    req.git_relay_hosts = vec!["git.internal.example".into()];
    req.prepare = Some(shell_argv(
        r#"
test "$(git ls-remote --get-url ssh://git@git.internal.example/org/dep.git)" = "https://git.internal.example/org/dep.git"
test "$(git ls-remote --get-url git@git.internal.example:org/dep.git)" = "https://git.internal.example/org/dep.git"
test "$(git ls-remote --get-url ssh://git@github.com/org/dep.git)" = "ssh://git@github.com/org/dep.git"
"#,
    ));

    let (status, body) = server_default.post_json("/v1/runs/start", &req);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (_, mut reader) = server_default.open_stream(&started.stream_path);
    let mut finished = None;
    while let Some(ev) = SecretTestServer::read_next_chunked_event(&mut reader) {
        if let RunStreamEventKind::Finished { result } = ev.event {
            finished = Some(*result);
            break;
        }
    }
    assert_eq!(finished.unwrap().outcome, RunOutcome::Exited { code: 0 });

    // Workstation with explicit `git_https_rewrite: false`: disables all
    // automatic SSH-to-HTTPS rewrites, including relay hosts.
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_string());
    let server_off = SecretTestServer::start_with_options(RunMode::Workstation, path, Some(false));
    let off_id = "ws-relay-off-1";
    upload_fixture(&server_off, off_id, repo, &fixture);
    let mut req_off = RunStartRequest::new(
        off_id,
        repo,
        &fixture.head,
        &fixture.tree,
        shell_argv(
            r#"
test "${GIT_CONFIG_COUNT-unset}" = "unset"
test "$(git ls-remote --get-url ssh://git@git.internal.example/org/dep.git)" = "ssh://git@git.internal.example/org/dep.git"
"#,
        ),
        BTreeMap::new(),
        20_000,
        0,
        RunOwner::Worktree("wt-ws-relay-off".into()),
    );
    req_off.version = RunVersion::V2;
    req_off.git_relay_phases = vec![RunPhase::Prepare];
    req_off.git_relay_hosts = vec!["git.internal.example".into()];
    req_off.prepare = Some(shell_argv(
        r#"
test "$GIT_CONFIG_COUNT" = "3"
test "$(git ls-remote --get-url ssh://git@git.internal.example/org/dep.git)" = "ssh://git@git.internal.example/org/dep.git"
"#,
    ));

    let (status, body) = server_off.post_json("/v1/runs/start", &req_off);
    assert_eq!(status, 202, "{body}");
    let started: RunStartResponse = serde_json::from_str(&body).unwrap();
    let (_, mut reader) = server_off.open_stream(&started.stream_path);
    let mut finished_off = None;
    while let Some(ev) = SecretTestServer::read_next_chunked_event(&mut reader) {
        if let RunStreamEventKind::Finished { result } = ev.event {
            finished_off = Some(*result);
            break;
        }
    }
    assert_eq!(
        finished_off.unwrap().outcome,
        RunOutcome::Exited { code: 0 }
    );
}
