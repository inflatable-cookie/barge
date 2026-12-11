use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use barge::container::{
    ContainerClass, ContainerEndReason, ContainerLeaseOutcome, ContainerLeaseRequest,
    ContainerOwner,
};
use barge::{os, Barge, SystemClock};
use barge_containers::colima::Colima;
use barge_containers::transport::{
    ColimaTransport, LeaseState, LeasedResource, LocalTransport, ProcessTransport, Signal,
    TransportProcess, TransportSpec,
};
use barge_containers::{Environment, Error, Invocation};

const BUDGET: Duration = Duration::from_secs(5);
const SECRET: &str = "workload-only marker: spaced 'quotes' = \\n \\c λ\n\n";

fn request(argv: &[&str]) -> TransportSpec {
    TransportSpec::new(
        argv.iter().map(Into::into).collect(),
        BUDGET,
        "transport test",
    )
}

fn private_request() -> TransportSpec {
    let mut request = request(&[
        "/bin/sh",
        "-c",
        r#"printf '%s\000%s\000%s\000' "$FIRST" "${SECOND-unset}" "$3"; exec /bin/cat"#,
        "workload",
        "first",
        "",
        "arg with spaces and 'quotes'",
    ]);
    request.env = Environment::from(BTreeMap::from([
        ("FIRST".to_owned(), SECRET.to_owned()),
        ("SECOND".to_owned(), String::new()),
    ]));
    request.stdin = Some(b"private input\0\xff\n".repeat(4096));
    request
}

fn assert_private_invocation(request: &TransportSpec, invocation: &Invocation) {
    for rendered in [
        format!("{request:?}"),
        format!("{invocation:?}"),
        format!("{:?}", invocation.arguments().collect::<Vec<_>>()),
    ] {
        assert!(!rendered.contains("workload-only marker"));
        assert!(!rendered.contains("private input"));
    }
}

#[expect(
    clippy::unwrap_used,
    reason = "fixture inputs and subprocess output are required"
)]
fn assert_private_output(transport: &dyn ProcessTransport, request: &TransportSpec) {
    let output = transport.output(request).unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let mut expected = format!("{SECRET}\0\0arg with spaces and 'quotes'\0").into_bytes();
    expected.extend_from_slice(request.stdin.as_ref().unwrap());
    assert_eq!(output.stdout, expected);
    assert!(output.stderr.is_empty());
}

#[test]
fn local_process_receives_exact_environment_and_stdin() {
    let request = private_request();
    let transport = LocalTransport::new();
    let invocation = transport.prepare(&request).unwrap();
    assert_eq!(invocation.program(), "/bin/sh");
    assert_private_invocation(&request, &invocation);
    assert_private_output(&transport, &request);
}

#[test]
fn shell_readonly_environment_names_round_trip() {
    assert_readonly_environment(&LocalTransport::new());
}

#[expect(
    clippy::unwrap_used,
    reason = "the transport fixture must run printenv"
)]
fn assert_readonly_environment(transport: &dyn ProcessTransport) {
    let mut request = request(&["/usr/bin/printenv", "UID"]);
    request.env = Environment::from(BTreeMap::from([("UID".to_owned(), SECRET.to_owned())]));
    let output = transport.output(&request).unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, format!("{SECRET}\n").as_bytes());
    assert!(output.stderr.is_empty());
}

#[test]
fn transport_adapters_can_offer_a_writable_stdin_pipe() {
    let mut process = Invocation::new(Command::new("/bin/cat"), "echo input", BUDGET)
        .with_piped_stdin()
        .spawn()
        .unwrap();
    let mut input = process.take_stdin().unwrap();
    input.write_all(b"private input").unwrap();
    drop(input);
    let mut received = Vec::new();
    process
        .take_stdout()
        .unwrap()
        .read_to_end(&mut received)
        .unwrap();
    assert!(process.wait().unwrap().success());
    assert_eq!(received, b"private input");
}

const FAKE_COLIMA: &str = r#"#!/bin/sh
set -eu
cd "$COLIMA_HOME"
export PATH="$COLIMA_HOME/bin" TMPDIR="$COLIMA_HOME"
printf '%s\n' "$@" >> argv
[ "$2" = --profile ] && [ "$3" = test-profile ] && [ "$4" = -- ] || exit 71
mode=$1
shift 4
case $mode in
  ssh)
    if [ "$1" = sudo ]; then
        [ "$2" = -n ] && [ "$3" = -u ] && [ "$4" = guest ] && [ "$5" = -- ] || exit 72
        shift 5
    fi
    # The guest sees an SSH pipe rather than the host's seekable input file.
    cat | "$@"
    ;;
  nerdctl)
    [ "$1" = exec ] || exit 73
    shift
    input=no
    if [ "$1" = --interactive ]; then input=yes; shift; fi
    if [ "$1" = --user ]; then [ "$2" = 1000:1000 ]; shift 2; fi
    if [ "$1" = --workdir ]; then cd "$2"; shift 2; fi
    [ "$1" = -- ] && [ "$2" = container-id ] || exit 74
    shift 2
    if [ "$input" = yes ]; then cat | "$@"; else exec "$@" </dev/null; fi
    ;;
  *) exit 75 ;;
esac
"#;

#[expect(
    clippy::unwrap_used,
    reason = "the test requires an executable fixture"
)]
fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[expect(
    clippy::unwrap_used,
    reason = "the isolated guest needs its core utilities"
)]
fn fake_colima(home: &Path) -> std::path::PathBuf {
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    for name in ["cat", "chmod", "dd", "mktemp", "mv", "rm", "uname", "wc"] {
        let source = std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
            .unwrap();
        symlink(source, bin.join(name)).unwrap();
    }
    let program = home.join("colima");
    executable(&program, FAKE_COLIMA);
    program
}

#[cfg(target_os = "macos")]
#[expect(
    clippy::unwrap_used,
    reason = "macOS cannot execute the Linux fixture ELF"
)]
fn install_native_relay_fixture(home: &Path) {
    let relay = home.join("relay-native");
    let native = Command::new("/usr/bin/cc")
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror"])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/transport/env_relay.c"
        ))
        .arg("-o")
        .arg(&relay)
        .output()
        .unwrap();
    assert!(
        native.status.success(),
        "{}",
        String::from_utf8_lossy(&native.stderr)
    );
    fs::set_permissions(&relay, fs::Permissions::from_mode(0o700)).unwrap();

    // The fake guest can consume an exact tail in one full-block read. The
    // production shell still chooses its normal portable byte-copy branch.
    let full_block = Command::new("/bin/dd")
        .args(["iflag=fullblock", "bs=1", "count=0"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
        .status
        .success();
    if full_block {
        let dd = home.join("bin/dd");
        fs::remove_file(&dd).unwrap();
        executable(
            &dd,
            r#"#!/bin/sh
if [ "$1" = bs=1 ] && [ "${2#count=}" -gt 0 ]; then
    bytes=${2#count=}
    shift 2
    set -- iflag=fullblock "bs=$bytes" count=1 "$@"
fi
exec /bin/dd "$@"
"#,
        );
    }

    let chmod = home.join("bin/chmod");
    fs::remove_file(&chmod).unwrap();
    // Only the real Linux guest needs to install a relay from bytes. The fake
    // guest links the prepared host executable once the frame is consumed.
    executable(
        &chmod,
        r#"#!/bin/sh
[ "$1" = 700 ] || exit 76
exec /bin/ln -f "$COLIMA_HOME/relay-native" "$2"
"#,
    );
}

#[test]
fn python_free_colima_targets_keep_values_off_the_command_line() {
    let fixture = tempfile::tempdir().unwrap();
    let binary = fake_colima(fixture.path());
    #[cfg(target_os = "macos")]
    install_native_relay_fixture(fixture.path());
    let colima = Colima::new(fixture.path(), "containerd").with_program(&binary);
    fs::create_dir(fixture.path().join("work dir 'quoted'")).unwrap();
    for target in [None, Some("container-id")] {
        let transport = ColimaTransport::new(&colima, "test-profile", target).unwrap();
        let mut request = private_request();
        request.user = Some(
            if target.is_some() {
                "1000:1000"
            } else {
                "guest"
            }
            .to_owned(),
        );
        request.workdir = Some("work dir 'quoted'".into());
        let invocation = transport.prepare(&request).unwrap();
        assert_private_invocation(&request, &invocation);
        assert_private_output(&transport, &request);
        assert_readonly_environment(&transport);

        let mut cwd = TransportSpec::new(vec!["/bin/pwd".into()], BUDGET, "probe workdir");
        cwd.workdir = request.workdir;
        cwd.user = request.user;
        let output = transport.output(&cwd).unwrap();
        assert!(output.status.success());
        assert!(output.stdout.ends_with(b"/work dir 'quoted'\n"));
    }
    let calls = fs::read_to_string(fixture.path().join("argv")).unwrap();
    assert!(calls.contains("ssh\n--profile\ntest-profile\n--\n"));
    assert!(calls.contains("nerdctl\n--profile\ntest-profile\n--\nexec\n--interactive\n"));
    assert!(!calls.contains("workload-only marker"));
    assert!(!calls.contains("private input"));
    assert!(fs::read_dir(fixture.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".barge-env.")
    }));

    fs::remove_file(&binary).unwrap();
    let transport = ColimaTransport::new(&colima, "test-profile", None).unwrap();
    let error = transport.spawn(&private_request()).unwrap_err();
    assert!(matches!(
        error,
        Error::Io {
            operation: "transport test",
            ..
        }
    ));
    for diagnostic in [error.to_string(), format!("{error:?}")] {
        assert!(!diagnostic.contains("workload-only marker"));
        assert!(!diagnostic.contains("private input"));
    }
}

#[test]
fn stage_and_collect_publish_binary_files_and_preserve_the_destination_on_failure() {
    let fixture = tempfile::tempdir().unwrap();
    let binary = fake_colima(fixture.path());
    // The guest has Linux mv -T. Emulate its successful rename with BSD mv
    // when running the fake guest on macOS.
    #[cfg(target_os = "macos")]
    {
        let mv = fixture.path().join("bin/mv");
        fs::remove_file(&mv).unwrap();
        executable(
            &mv,
            "#!/bin/sh\n[ \"$1\" = -fT ] && [ \"$2\" = -- ] && [ ! -d \"$4\" ] || exit 1\nexec /bin/mv -f -- \"$3\" \"$4\"\n",
        );
    }
    let colima = Colima::new(fixture.path(), "containerd").with_program(binary);
    let vm = ColimaTransport::new(&colima, "test-profile", None).unwrap();
    let container = ColimaTransport::new(&colima, "test-profile", Some("container-id")).unwrap();
    let transports: [&dyn ProcessTransport; 3] = [&LocalTransport::new(), &vm, &container];
    let source = fixture.path().join("upload");
    let remote = fixture.path().join("staged 'file' with spaces");
    let destination = fixture.path().join("download");
    let contents = b"file content\0\xff\n".repeat(4096);
    fs::write(&source, &contents).unwrap();
    for transport in transports {
        transport.stage_file(&source, &remote, BUDGET).unwrap();
        transport
            .collect_file(&remote, &destination, BUDGET)
            .unwrap();
        assert_eq!(fs::read(&destination).unwrap(), contents);
        assert!(transport
            .collect_file(&fixture.path().join("absent"), &destination, BUDGET)
            .is_err());
        assert_eq!(fs::read(&destination).unwrap(), contents);
        fs::remove_file(&remote).unwrap();
        fs::remove_file(&destination).unwrap();
    }
}

#[test]
fn sending_term_reaches_the_leader_and_child() {
    let request = request(&[
        "/bin/sh",
        "-c",
        r#"
trap 'wait "$child"; exit 42' TERM
/bin/sh -c 'trap "echo child-stopped; exit 0" TERM; echo child-ready; while :; do sleep 1; done' &
child=$!
echo leader-ready
wait "$child"
"#,
    ]);
    let mut process = LocalTransport::new().spawn(&request).unwrap();
    let mut stdout = BufReader::new(process.take_stdout().unwrap());
    let mut ready = [String::new(), String::new()];
    for line in &mut ready {
        stdout.read_line(line).unwrap();
    }
    ready.sort();
    assert_eq!(ready, ["child-ready\n", "leader-ready\n"]);
    process.signal(Signal::Terminate).unwrap();
    assert_eq!(process.wait().unwrap().code(), Some(42));
    let mut line = String::new();
    stdout.read_to_string(&mut line).unwrap();
    assert_eq!(line, "child-stopped\n");
}

#[expect(
    clippy::unwrap_used,
    reason = "the process fixture must report its group leader"
)]
fn group(timeout: Duration) -> (TransportProcess, BufReader<std::process::ChildStdout>, i32) {
    let mut request = request(&["/bin/sh", "-c", r#"sleep 20 & printf '%s\n' "$$"; wait"#]);
    request.timeout = timeout;
    let mut process = LocalTransport::new().spawn(&request).unwrap();
    let mut stdout = BufReader::new(process.take_stdout().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    (process, stdout, line.trim().parse().unwrap())
}

fn assert_group_closed(mut stdout: BufReader<std::process::ChildStdout>, leader: i32) {
    let mut fd = libc::pollfd {
        fd: stdout.get_ref().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll reads and writes one initialized descriptor record.
    assert_eq!(unsafe { libc::poll(&mut fd, 1, 2000) }, 1);
    // The descendant inherited this pipe. EOF proves its descriptor closed.
    assert!(matches!(stdout.read(&mut [0]), Ok(0)));
    // SAFETY: the exact child PID was reported by the fixture. WNOHANG
    // prevents waiting if the leader was unexpectedly left running.
    let reaped = unsafe { libc::waitpid(leader, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(reaped, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn kill_and_drop_close_the_group_and_reap_its_leader() {
    let (mut process, stdout, leader) = group(BUDGET);
    process.kill_group();
    assert_eq!(
        process.try_wait().unwrap().unwrap().signal(),
        Some(libc::SIGKILL)
    );
    assert_group_closed(stdout, leader);

    let (process, stdout, leader) = group(BUDGET);
    drop(process);
    assert_group_closed(stdout, leader);
}

#[test]
fn deadline_closes_the_group_even_without_polling() {
    let (mut process, mut stdout, leader) = group(Duration::from_secs(1));
    // This blocks on the descendants' pipe until the watchdog kills them.
    assert_eq!(stdout.read(&mut [0]).unwrap(), 0);
    assert!(matches!(
        process.try_wait(),
        Err(Error::Deadline("transport test"))
    ));
    assert_eq!(
        process.try_wait().unwrap().unwrap().signal(),
        Some(libc::SIGKILL)
    );
    assert_group_closed(stdout, leader);
}

#[test]
fn completion_before_deadline_is_preserved_for_a_late_poll() {
    let mut request = request(&["/bin/sh", "-c", "printf done"]);
    request.timeout = Duration::from_secs(1);
    let started = Instant::now();
    let mut process = LocalTransport::new().spawn(&request).unwrap();
    let mut output = Vec::new();
    process
        .take_stdout()
        .unwrap()
        .read_to_end(&mut output)
        .unwrap();
    assert_eq!(output, b"done");
    // The pipe closes on exit. Delay the first poll until the deadline has
    // passed to exercise the watchdog's recorded observation.
    std::thread::sleep(
        request.timeout.saturating_sub(started.elapsed()) + Duration::from_millis(50),
    );
    assert!(process.try_wait().unwrap().unwrap().success());
    assert!(process.wait().unwrap().success());
}

#[test]
fn a_local_transport_can_hold_release_and_return_a_real_lease() {
    let state = tempfile::tempdir().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let account =
        Barge::open_with(state.path(), os::platform(), Arc::new(SystemClock::new())).unwrap();
    fs::write(
        state.path().join("container-profiles.json"),
        r#"{"profiles":[{"name":"test-profile","max":1}]}"#,
    )
    .unwrap();
    let request = ContainerLeaseRequest {
        profile: "test-profile".to_owned(),
        project: "unit-test".to_owned(),
        owner: ContainerOwner::Checkout(checkout.path().to_path_buf()),
        class: ContainerClass::Worker,
        hold: true,
        wait: None,
    };
    let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap() else {
        panic!("expected held reservation");
    };
    let mut resource = LeasedResource::new(LocalTransport::new(), Some(lease));
    assert_eq!(resource.lease_state(), LeaseState::Held);
    assert_eq!(resource.lease().unwrap().profile(), "test-profile");
    assert_eq!(account.container_status().unwrap()[0].ended, None);
    assert_private_output(resource.transport(), &private_request());
    resource.release().unwrap();
    assert_eq!(resource.lease_state(), LeaseState::Reserved);
    assert_eq!(
        account.container_status().unwrap()[0].ended.unwrap().reason,
        ContainerEndReason::HoldReleased,
    );
    resource.return_lease().unwrap();
    resource.return_lease().unwrap();
    assert_eq!(resource.lease_state(), LeaseState::Returned);
    assert!(account.container_status().unwrap().is_empty());
}

#[test]
fn spawn_errors_distinguish_missing_program_and_directory() {
    let root = tempfile::tempdir().unwrap();
    let mut missing = Command::new("barge-missing-test-program");
    missing.env("PATH", root.path());
    let error = Invocation::new(missing, "test command", BUDGET)
        .status()
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("program barge-missing-test-program was not found"),
        "{error}"
    );
    let mut missing_dir = Command::new("/bin/sh");
    missing_dir.current_dir(root.path().join("missing"));
    let error = Invocation::new(missing_dir, "test command", BUDGET)
        .status()
        .unwrap_err();
    assert!(
        error.to_string().contains("working directory") && error.to_string().contains("is missing"),
        "{error}"
    );
}
