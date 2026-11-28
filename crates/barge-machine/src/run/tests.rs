use std::io::Write;
use std::process::Command;
use std::sync::Mutex;

use barge::run::{Fallback, PlatformConstraint, Resolution, RunSource};

use super::*;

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
    let request = RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        source: RunSource {
            repo: REPO.to_owned(),
            base: BASE.to_owned(),
            tree: BASE.to_owned(),
            bundle: Some(tmp.path().join("unused.bundle")),
            patch: None,
        },
        command: vec!["test".to_owned()],
        env: Default::default(),
        budget: Duration::from_secs(10),
        fallback: Fallback::RemoteOnly,
        owner: RunOwner::Checkout(tmp.path().to_owned()),
    };
    let Resolution::Remote { lease } = barge.run_resolve(&request, None, &mut |_| {}).unwrap()
    else {
        panic!("fixture must resolve to a machine");
    };
    (tmp, lease, request)
}

#[derive(Default)]
struct Fake {
    reject_have: bool,
    reject_start: bool,
    lose_start: bool,
    lose_stream: bool,
    lose_result: bool,
    toolchain_failure: bool,
    started: Mutex<Option<RunStartRequest>>,
    cancelled: AtomicBool,
    silent: Option<(mpsc::SyncSender<()>, Mutex<mpsc::Receiver<()>>)>,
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
                started_ms: 1,
                finished_ms: 2,
                waking_ms: None,
                outcome,
                log: LogRef {
                    digest: digest(b"stdout\xff"),
                    location: format!("{LOG_PATH}{}", start.request_id),
                },
                area: None,
            },
        )
    }
}

impl Transport for Fake {
    fn have(&self, request: &RunHaveRequest) -> Result<RunHaveResponse> {
        if self.reject_have {
            return Err(Error::refused("mirror unavailable"));
        }
        Ok(RunHaveResponse::new(&request.repo, vec![BASE.to_owned()]))
    }

    fn upload(&self, _: &RunUploadRequest) -> Result<RunUploadResponse> {
        panic!("the fake mirror already has the base and no patch was requested");
    }

    fn start(&self, request: &RunStartRequest) -> Result<()> {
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
        Ok(())
    }

    fn stream(
        &self,
        _: &str,
        _: Duration,
        events: &mut dyn FnMut(RunStreamEvent) -> Result<bool>,
    ) -> Result<()> {
        if self.lose_stream {
            return Err(Error::new(ErrorKind::Unreachable, "stream lost"));
        }
        let outcome = if let Some((_, wait)) = &self.silent {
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
        if self.lose_result {
            return Err(Error::new(ErrorKind::Unreachable, "result lost"));
        }
        Ok(self.final_result(RunOutcome::Exited { code: 42 }))
    }

    fn cancel(&self, _: &str) {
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
    let (_tmp, lease, request) = fixture();
    execute(
        fake,
        &lease,
        &request,
        initial_result(&lease, &request),
        events,
        cancel,
    )
}

#[test]
fn maps_pre_start_failures_to_infrastructure() {
    let (_tmp, lease, request) = fixture();
    let missing = run_remote(&lease, &request, &mut |_| {}).unwrap();
    assert!(matches!(
        missing.outcome,
        RunOutcome::Infrastructure {
            stage: RunStage::Waking,
            ..
        }
    ));
    assert_eq!(missing.platform, *lease.platform());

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

    let unknown = Fake {
        lose_stream: true,
        lose_result: true,
        ..Fake::default()
    };
    let error = execute_fake(&unknown, &mut |_| {}, None).unwrap_err();
    assert!(error.message().contains("outcome of remote run"));
    assert!(unknown.cancelled.load(Ordering::Relaxed));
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
    let quiet = Fake {
        silent: Some((sent, Mutex::new(wait))),
        ..Fake::default()
    };
    let flag = AtomicBool::new(true);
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
    assert_eq!(
        active
            .finish(Duration::from_secs(5), &mut |_| {}, Some(&flag))
            .unwrap()
            .outcome,
        RunOutcome::Cancelled
    );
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
        patch: None,
    };
    let prepare =
        |source: &RunSource| Source::prepare(source, || Ok(origin.path().to_owned())).unwrap();
    let (cold, _) = prepare(&source).upload(&[], None).unwrap();
    git(mirror.path(), &["init", "--bare", "--quiet"]);
    std::fs::write(mirror.path().join("cold.bundle"), &cold).unwrap();
    assert!(git(mirror.path(), &["bundle", "unbundle", "cold.bundle"]).starts_with(&first));
    git(mirror.path(), &["update-ref", "refs/heads/base", &first]);

    source.base = second.clone();
    let prepared = prepare(&source);
    assert_eq!(prepared.commits, [second.clone(), first.clone()]);
    let (warm, _) = prepared.upload(std::slice::from_ref(&first), None).unwrap();
    assert!(String::from_utf8_lossy(&warm).contains(&format!("-{first} first")));
    std::fs::write(mirror.path().join("warm.bundle"), &warm).unwrap();
    assert!(git(mirror.path(), &["bundle", "unbundle", "warm.bundle"]).starts_with(&second));
    assert!(prepare(&source)
        .upload(&[second], None)
        .unwrap()
        .0
        .is_empty());
    assert_eq!(git(origin.path(), &["show-ref"]), refs);
}
