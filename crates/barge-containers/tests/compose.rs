use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use barge_containers::compose::{
    parse_progress, Compose, ComposeSpec, DownOptions, ExecSpec, KillOptions, LogsOptions,
    ManagedStop, OutputStream, ProgressKind, PsScope, PullPolicy, StopOutcome, UpOptions,
};
use barge_containers::parse::{ContainerHealth, ContainerLifecycle};
use barge_containers::{colima::Colima, Docker, Error, Nerdctl};
use serde_json::json;
use tempfile::TempDir;

const ID: &str = "c0ffee1234567890c0ffee1234567890c0ffee1234567890c0ffee1234567890";
const OTHER_ID: &str = "ba5eba1112345678ba5eba1112345678ba5eba1112345678ba5eba1112345678";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Fixture(TempDir);

impl Fixture {
    fn new() -> io::Result<Self> {
        tempfile::tempdir().map(Self)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, value: impl AsRef<[u8]>) -> io::Result<()> {
        fs::write(self.path(name), value)
    }

    fn engine(&self, name: &str, body: &str) -> io::Result<PathBuf> {
        let script = format!(
            "#!/bin/sh\nroot=${{0%/*}}\nprintf '%s\\n' \"$*\" >> \"$root/calls\"\n{body}\n"
        );
        self.write(name, script)?;
        let path = self.path(name);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    fn calls(&self) -> io::Result<String> {
        fs::read_to_string(self.path("calls"))
    }

    fn inspect_row(&self, id: &str, project: &str, status: &str) -> io::Result<()> {
        self.write(
            "inspect",
            json!([{
                "Id": id, "Name": "/demo-api-1",
                "Config": {"Labels": {"com.docker.compose.project": project, "com.docker.compose.service": "api", "org.example.owner": "test"}},
                "State": {"Status": status, "Running": status == "running"}
            }])
            .to_string(),
        )
    }
}

#[test]
fn docker_compose_routes_operations_and_delivers_exec_secrets_privately() {
    let fixture = Fixture::new().unwrap();
    let docker = fixture
        .engine(
            "docker",
            r#"
[ "$1 $2 $3" = '--context builder compose' ] || exit 90
[ "$PWD" = / ] || exit 91
[ "$INTERPOLATION" = fixture-interpolation-token ] || exit 92
if read -r unexpected; then exit 93; fi
case " $* " in
  *' up '*)
    printf ' Image postgres:16 Pulling\n' >&2
    # The caller must see Pulling while this Compose invocation is running.
    while [ ! -f "$root/progress-seen" ]; do /bin/sleep 0.01; done
    # Even an identifier that embeds the full secret is suppressed.
    printf 'Container demo-fixture-interpolation-token-1 Starting\n' >&2
    printf 'Container demo-api-1 Started\r\nraw stdout without newline'
    ;;
  *' down '*) printf 'Container demo-api-1 Removed\n' >&2 ;;
  *' logs '*) printf '%s\n' '2030-01-01 api log line' ;;
  *' exec '*)
    [ -n "$WORKLOAD_SECRET" ] || exit 94
    if [ -f "$root/exec-fail" ]; then
      printf '%s\n' "$WORKLOAD_SECRET" >&2
      exit 17
    fi
    printf '%s' "$WORKLOAD_SECRET"
    ;;
  *) exit 95 ;;
esac
"#,
        )
        .unwrap();
    let mut spec = ComposeSpec::new(
        Docker::new().with_program(docker).with_context("builder"),
        "demo",
        vec!["compose.yml".into(), "compose.test.yml".into()],
    );
    spec.working_dir = Some(fixture.0.path().to_path_buf());
    spec.profiles = vec!["test".into()];
    spec.env_files = vec!["base.env".into(), "local.env".into()];
    let interpolation = "fixture-interpolation-token";
    spec.env = BTreeMap::from([("INTERPOLATION".into(), interpolation.into())]).into();
    assert!(!format!("{spec:?}").contains(interpolation));
    let compose = Compose::new(spec).unwrap();

    let mut options = UpOptions::default();
    options.detached = true;
    options.build = true;
    options.pull = PullPolicy::Missing;
    options.remove_orphans = true;
    options.force_recreate = true;
    options.no_deps = true;
    options.services = vec!["api".into(), "_worker".into()];
    let lines = RefCell::new(Vec::new());
    let on_output = |stream, line: &[u8]| lines.borrow_mut().push((stream, line.to_vec()));
    options.on_output_line = Some(&on_output);
    let mut events = Vec::new();
    compose
        .up(&options, TIMEOUT, |event| {
            if event.kind == ProgressKind::Pulling {
                fixture.write("progress-seen", "").unwrap();
            }
            events.push(event);
        })
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].kind, ProgressKind::Started);
    assert_eq!(events[1].service("demo"), "api");
    let lines = lines.into_inner();
    assert!(lines.contains(&(OutputStream::Stderr, b" Image postgres:16 Pulling".to_vec())));
    assert!(lines.contains(&(OutputStream::Stdout, b"raw stdout without newline".to_vec())));
    assert_eq!(lines.len(), 4);

    let mut down = DownOptions::default();
    compose.down(&down, TIMEOUT).unwrap();
    down.remove_volumes = true;
    down.remove_orphans = true;
    down.grace_secs = Some(5);
    compose
        .down_with_progress(&down, TIMEOUT, |event| {
            assert_eq!(event.kind, ProgressKind::Removed);
        })
        .unwrap();

    let mut logs = LogsOptions::default();
    logs.tail = Some(12);
    logs.services = vec!["api".into()];
    logs.timestamps = true;
    assert_eq!(
        compose.logs(&logs, TIMEOUT).unwrap().stdout,
        b"2030-01-01 api log line\n"
    );

    let secret = "fixture-exec-token\nsecond line, with =";
    let mut exec = ExecSpec::new("api", vec!["workload".into(), "--check".into()]);
    exec.env = BTreeMap::from([("WORKLOAD_SECRET".into(), secret.into())]).into();
    let invocation = compose.exec_invocation(&exec, TIMEOUT).unwrap();
    assert!(invocation
        .arguments()
        .all(|arg| !arg.to_string_lossy().contains("fixture-exec-token")));
    assert_eq!(
        compose.exec(&exec, TIMEOUT).unwrap().stdout,
        secret.as_bytes()
    );
    fixture.write("exec-fail", "").unwrap();
    let error = compose.exec(&exec, TIMEOUT).unwrap_err();
    assert!(matches!(error, Error::Failed { status, .. } if status.code() == Some(17)));
    assert!(!format!("{error:?} {error}").contains("fixture-exec-token"));

    let calls = fixture.calls().unwrap();
    assert!(calls.contains(&format!("--project-directory {0} --file {0}/compose.yml --file {0}/compose.test.yml --env-file {0}/base.env --env-file {0}/local.env --profile test", fixture.0.path().display())));
    assert!(calls.contains(" up --detach --build --remove-orphans --force-recreate --no-deps --pull=missing api _worker"));
    assert!(calls.lines().any(|line| line.ends_with(" down")));
    assert!(calls.contains(" down --volumes --remove-orphans --timeout=5"));
    assert!(calls.contains(" logs --no-color --timestamps --tail=12 api"));
    assert!(
        calls.contains(" exec -T --interactive=false --env WORKLOAD_SECRET api workload --check")
    );
    assert!(!calls.contains(interpolation));
    assert!(!calls.contains("fixture-exec-token"));
}

#[test]
fn nerdctl_rejects_no_deps_without_starting_a_client() {
    let fixture = Fixture::new().unwrap();
    let program = fixture.engine("engine", "exit 90").unwrap();
    let colima = Colima::new(fixture.0.path(), "containerd").with_program(&program);
    let mut options = UpOptions::default();
    options.no_deps = true;
    options.services.push("api".into());
    for engine in [
        Nerdctl::direct().with_program(program),
        Nerdctl::colima(colima, "vm").unwrap(),
    ] {
        let compose =
            Compose::new(ComposeSpec::new(engine, "demo", vec!["compose.yml".into()])).unwrap();
        assert!(matches!(
            compose.up_invocation(&options, TIMEOUT),
            Err(Error::InvalidSpec(
                "nerdctl Compose up does not support --no-deps"
            ))
        ));
        assert!(matches!(
            compose.up(&options, TIMEOUT, |_| {}),
            Err(Error::InvalidSpec(
                "nerdctl Compose up does not support --no-deps"
            ))
        ));
    }
    assert!(!fixture.path("calls").exists());
}

#[test]
fn compose_kill_and_bounded_failure_output() {
    let fixture = Fixture::new().unwrap();
    let docker = fixture
        .engine(
            "docker",
            r#"
case "$*" in
  *' kill'|*' kill --signal SIGTERM worker') ;;
  *' up'|*' down --remove-orphans')
    /usr/bin/head -c 20000 /dev/zero
    /usr/bin/head -c 20000 /dev/zero >&2
    printf 'stdout fixture-secret'
    printf 'stderr fixture-secret' >&2
    exit 7 ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(docker),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    compose.kill(&KillOptions::default(), TIMEOUT).unwrap();
    let mut kill = KillOptions::default();
    kill.signal = Some("SIGTERM".into());
    kill.services.push("worker".into());
    compose.kill(&kill, TIMEOUT).unwrap();
    let mut down = DownOptions::default();
    down.remove_orphans = true;
    for (operation, error) in [
        ("compose down", compose.down(&down, TIMEOUT).unwrap_err()),
        (
            "compose up",
            compose
                .up(&UpOptions::default(), TIMEOUT, |_| {})
                .unwrap_err(),
        ),
    ] {
        assert!(!format!("{error:?} {error}").contains("fixture-secret"));
        assert!(
            matches!(error, Error::Failed { operation: actual, status, output: Some(_) }
            if actual == operation && status.code() == Some(7)),
            "{error}"
        );
        let Error::Failed {
            output: Some(output),
            ..
        } = error
        else {
            return;
        };
        assert_eq!(output.stdout().len(), 16 * 1024);
        assert_eq!(output.stderr().len(), 16 * 1024);
        assert!(output.stdout().ends_with(b"stdout fixture-secret"));
        assert!(output.stderr().ends_with(b"stderr fixture-secret"));
    }
}

#[test]
fn up_cancellation_reaps_the_client_and_kills_its_descendant() {
    let fixture = Fixture::new().unwrap();
    let docker = fixture
        .engine(
            "docker",
            r#"
/bin/sleep 30 &
printf '%s %s\n' "$$" "$!"
wait
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(docker),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    let stop = AtomicBool::new(true);
    let mut options = UpOptions::default();
    options.stop_requested = Some(&stop);
    assert!(matches!(
        compose.up(&options, TIMEOUT, |_| {}),
        Err(Error::Cancelled("compose up"))
    ));
    assert!(!fixture.path("calls").exists());

    let pids = RefCell::new(Vec::<i32>::new());
    let on_output = |stream, line: &[u8]| {
        assert_eq!(stream, OutputStream::Stdout);
        pids.borrow_mut().extend(
            std::str::from_utf8(line)
                .unwrap()
                .split_whitespace()
                .map(|pid| pid.parse::<i32>().unwrap()),
        );
        stop.store(true, Ordering::Relaxed);
    };
    stop.store(false, Ordering::Relaxed);
    options.on_output_line = Some(&on_output);
    assert!(matches!(
        compose.up(&options, TIMEOUT, |_| {}),
        Err(Error::Cancelled("compose up"))
    ));
    let pids = pids.into_inner();
    assert_eq!(pids.len(), 2);
    // SAFETY: waitpid does not write to a null status pointer. WNOHANG does
    // not block if the child is still running.
    let wait = unsafe { libc::waitpid(pids[0], std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(wait, -1);
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let output = Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pids[1].to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8(output.stdout).unwrap();
        if state.trim().is_empty() || state.trim().starts_with('Z') {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Compose descendant is alive: {state}"
        );
    }
}

#[test]
fn up_invocation_and_followed_logs_stream_while_the_client_is_live() {
    let fixture = Fixture::new().unwrap();
    let docker = fixture
        .engine(
            "docker",
            r#"
case "$*" in
  *' up --detach api') printf 'up ready\n' ;;
  *' logs --no-color --follow api') printf 'logs ready\n' ;;
  *) exit 90 ;;
esac
while [ ! -f "$root/continue" ]; do /bin/sleep 0.01; done
while [ "$#" -gt 1 ] && [ "$1" != --env-file ]; do shift; done
/bin/cat "$2"
"#,
        )
        .unwrap();
    let mut spec = ComposeSpec::new(
        Docker::new().with_program(docker),
        "demo",
        vec!["compose.yml".into()],
    );
    let mut interpolation = tempfile::NamedTempFile::new_in(fixture.0.path()).unwrap();
    writeln!(interpolation, "VALUE=kept-for-client").unwrap();
    spec.env_files.push(interpolation.path().to_path_buf());
    let compose = Compose::new(spec).unwrap();
    let mut up = UpOptions::default();
    up.detached = true;
    for invalid in ["", "--other"] {
        up.services = vec![invalid.into()];
        assert!(matches!(
            compose.up_invocation(&up, TIMEOUT),
            Err(Error::InvalidSpec(_))
        ));
    }
    up.services = vec!["api".into()];
    let mut logs = LogsOptions::default();
    logs.follow = true;
    logs.services = vec!["api".into()];
    for (invocation, ready) in [
        (compose.up_invocation(&up, TIMEOUT).unwrap(), "up ready\n"),
        (
            compose.logs_invocation(&logs, TIMEOUT).unwrap(),
            "logs ready\n",
        ),
    ] {
        let mut running = invocation.spawn().unwrap();
        let mut reader = BufReader::new(running.take_stdout().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, ready);
        assert_eq!(running.try_wait().unwrap(), None);
        fixture.write("continue", "").unwrap();
        let mut remaining = String::new();
        reader.read_to_string(&mut remaining).unwrap();
        assert_eq!(remaining, "VALUE=kept-for-client\n");
        assert!(running.wait().unwrap().success());
        fs::remove_file(fixture.path("continue")).unwrap();
    }
}

#[test]
fn fileless_ps_queries_the_project_label_and_inspects_full_ids() {
    let fixture = Fixture::new().unwrap();
    let docker = fixture.engine("docker", r#"
case "$*" in
  'ps --no-trunc --filter label=com.docker.compose.project=demo --format {{.ID}}') ;;
  'ps --all --no-trunc --filter label=com.docker.compose.project=demo --format {{.ID}}') /bin/cat "$root/id" ;;
  'container inspect '*) /bin/cat "$root/inspect" ;;
  *) exit 90 ;;
esac
"#).unwrap();
    let mut spec = ComposeSpec::new(Docker::new().with_program(docker), "demo", vec![]);
    spec.working_dir = Some(fixture.path("nonexistent-project-directory"));
    let compose = Compose::new(spec).unwrap();
    assert!(matches!(
        compose.up_invocation(&UpOptions::default(), TIMEOUT),
        Err(Error::InvalidSpec(_))
    ));
    assert!(!fixture.path("calls").exists());
    assert!(compose.ps(PsScope::Running, TIMEOUT).unwrap().is_empty());
    fixture.write("id", ID).unwrap();
    fixture.write("inspect", json!([{
        "Id": ID, "Name": "/demo-api-1",
        "Config": {"Labels": {"com.docker.compose.project": "demo", "com.docker.compose.service": "api"}},
        "State": {"Status": "exited", "Running": false},
        "NetworkSettings": {"Ports": {"80/tcp": [{"HostIp": "::", "HostPort": "8080"}], "443/tcp": null}}
    }]).to_string()).unwrap();
    let rows = compose.ps(PsScope::All, TIMEOUT).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, ID);
    assert_eq!(rows[0].name, "demo-api-1");
    assert_eq!(rows[0].service, "api");
    assert_eq!(rows[0].state.lifecycle, ContainerLifecycle::Exited);
    assert_eq!(rows[0].ports.len(), 2);
    assert_eq!(rows[0].ports[0].host_port, 0);
    assert_eq!(rows[0].ports[1].host_port, 8080);
    assert_eq!(rows[0].ports[1].host_address, "::");
    assert!(fixture
        .calls()
        .unwrap()
        .contains(&format!("container inspect {ID}")));
    fixture.inspect_row(ID, "foreign", "exited").unwrap();
    assert!(matches!(
        compose.ps(PsScope::All, TIMEOUT),
        Err(Error::InvalidOutput(_))
    ));
}

#[test]
fn compose_ps_reads_docker_json_and_nerdctl_array_and_json_lines() {
    let fixture = Fixture::new().unwrap();
    let docker = fixture
        .engine(
            "docker",
            r#"
case "$*" in
  *'ps --format=json --all') /bin/cat "$root/rows" ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(docker),
        "demo",
        vec!["docker.yml".into()],
    ))
    .unwrap();
    let docker_row = json!({
        "ID": ID, "Name": "demo-api-1", "Service": "api", "State": "running", "Health": "starting",
        "Labels": {"com.docker.compose.project": "demo", "key": "commas,and=equals"},
        "Publishers": [{"URL": "::", "TargetPort": 80, "PublishedPort": 8080, "Protocol": "tcp"}]
    });
    fixture.write("rows", format!("{docker_row}\n")).unwrap();
    let rows = compose.ps(PsScope::All, TIMEOUT).unwrap();
    assert_eq!(rows[0].id, ID);
    assert_eq!(rows[0].name, "demo-api-1");
    assert_eq!(rows[0].service, "api");
    assert_eq!(rows[0].state.lifecycle, ContainerLifecycle::Running);
    assert_eq!(rows[0].state.health, ContainerHealth::Starting);
    assert_eq!(rows[0].labels["key"], "commas,and=equals");
    assert_eq!(rows[0].ports[0].host_address, "::");
    assert_eq!(rows[0].ports[0].host_port, 8080);
    assert_eq!(rows[0].ports[0].container_port, 80);
    assert_eq!(rows[0].ports[0].protocol, "tcp");

    let nerdctl = fixture
        .engine(
            "nerdctl",
            r#"
[ "$1 $2 $3 $4" = '--namespace build --address /tmp/fixture.sock' ] || exit 90
shift 4
case "$*" in
  *'ps --format=json') /bin/cat "$root/rows" ;;
  'container inspect '*) /bin/cat "$root/inspect" ;;
  *'stop --timeout=2') ;;
  *'down --volumes') ;;
  *) exit 91 ;;
esac
"#,
        )
        .unwrap();
    let mut spec = ComposeSpec::new(
        Nerdctl::direct()
            .with_program(nerdctl)
            .with_namespace("build")
            .with_address("/tmp/fixture.sock"),
        "demo",
        vec!["nerdctl.yml".into()],
    );
    spec.env_files.push("local.env".into());
    let compose = Compose::new(spec).unwrap();
    let first = json!({"ID": ID, "Name": "demo_api_1", "Service": "api", "State": "exited", "Publishers": null});
    let second = json!({"ID": OTHER_ID, "Name": "demo_worker_1", "Service": "worker", "State": "running", "Publishers": [], "Labels": {}});
    fixture.inspect_row(ID, "demo", "exited").unwrap();
    for listing in [
        format!("[{first},{second}]"),
        format!("{first}\n{second}\n"),
    ] {
        fixture.write("rows", listing).unwrap();
        let rows = compose.ps(PsScope::Running, TIMEOUT).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state.lifecycle, ContainerLifecycle::Exited);
        assert_eq!(rows[0].labels["org.example.owner"], "test");
        assert!(rows[0].ports.is_empty());
        assert_eq!(rows[1].id, OTHER_ID);
    }
    for listing in ["", "[]", "null"] {
        fixture.write("rows", listing).unwrap();
        assert!(compose.ps(PsScope::Running, TIMEOUT).unwrap().is_empty());
    }
    fixture
        .write("rows", format!("{first}\nnot-json fixture-token\n"))
        .unwrap();
    let error = compose.ps(PsScope::Running, TIMEOUT).unwrap_err();
    assert!(matches!(error, Error::InvalidOutput(_)));
    assert!(!format!("{error:?} {error}").contains("fixture-token"));

    let mut down = DownOptions::default();
    down.grace_secs = Some(2);
    down.remove_volumes = true;
    compose.down(&down, TIMEOUT).unwrap();
    let calls = fixture.calls().unwrap();
    assert!(calls.contains("/local.env stop --timeout=2"));
    assert!(calls.contains("/local.env down --volumes"));
    assert!(!calls.contains("down --timeout"));
}

#[test]
fn direct_nerdctl_routes_logs_and_exec_without_env_values_in_argv() {
    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine(
            "nerdctl",
            r#"
[ "$1 $2 $3" = '--namespace build compose' ] || exit 90
case "$*" in
  *' logs --no-color --timestamps --tail=2 api') printf 'api log\n' ;;
  *' exec -T --interactive=false --env WORKLOAD api command')
    [ "$WORKLOAD" = 'direct fixture secret' ] || exit 91
    printf 'executed\n'
    ;;
  *' exec -T=false --workdir /app --user 1000:1000 -e TOKEN api command')
    [ "$TOKEN" = 'inherited fixture secret' ] || exit 93
    IFS= read -r line || exit 94
    printf '%s\n' "$line"
    ;;
  *) exit 92 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Nerdctl::direct()
            .with_program(program)
            .with_namespace("build")
            .with_env(BTreeMap::from([(
                "TOKEN".into(),
                "inherited fixture secret".into(),
            )])),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    let mut logs = LogsOptions::default();
    logs.tail = Some(2);
    logs.services = vec!["api".into()];
    logs.timestamps = true;
    assert_eq!(compose.logs(&logs, TIMEOUT).unwrap().stdout, b"api log\n");

    let mut request = ExecSpec::new("api", vec!["command".into()]);
    let secret = "direct fixture secret";
    request.env = BTreeMap::from([("WORKLOAD".into(), secret.into())]).into();
    assert_eq!(
        compose.exec(&request, TIMEOUT).unwrap().stdout,
        b"executed\n"
    );
    request.env = Default::default();
    request.workdir = Some("/app".into());
    request.user = Some("1000:1000".into());
    request.interactive = true;
    request.tty = true;
    for name in ["KEY=SECRET", "KEY\0", "TWO WORDS", "3TOKEN", ""] {
        request.passthrough_env_names = vec![name.into()];
        let error = compose.exec_invocation(&request, TIMEOUT).unwrap_err();
        assert!(matches!(error, Error::InvalidSpec(_)));
        assert!(!format!("{error:?} {error}").contains("SECRET"));
    }
    request.passthrough_env_names = vec!["TOKEN".into()];
    let mut running = compose
        .exec_invocation(&request, TIMEOUT)
        .unwrap()
        .with_piped_stdin()
        .spawn()
        .unwrap();
    running
        .take_stdin()
        .unwrap()
        .write_all(b"interactive input\n")
        .unwrap();
    let mut output = String::new();
    running
        .take_stdout()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert!(running.wait().unwrap().success());
    assert_eq!(output, "interactive input\n");
    let calls = fixture.calls().unwrap();
    assert!(!calls.contains(secret));
    assert!(!calls.contains("inherited fixture secret"));
}

#[test]
fn colima_compose_prepares_file_backed_commands_before_the_home_exists() {
    let fixture = Fixture::new().unwrap();
    let program = fixture.engine("colima", r#"
[ "$COLIMA_HOME" = "$root/colima-home" ] || exit 90
[ "$LIMA_HOME" = "$root/lima-home" ] || exit 91
[ "$1 $2 $3 $4 $5" = 'nerdctl --profile vm -- compose' ] || exit 92
case "$*" in
  *'--project-directory /guest checkout --file /guest checkout/compose.yml --env-file /guest checkout/local.env up --detach') ;;
  *) exit 93 ;;
esac
"#).unwrap();
    let home = fixture.path("colima-home");
    let colima = Colima::new(&home, "containerd")
        .with_lima_home(fixture.path("lima-home"))
        .with_program(program);
    let mut spec = ComposeSpec::new(
        Nerdctl::colima(colima, "vm").unwrap(),
        "demo",
        vec!["compose.yml".into()],
    );
    spec.env_files.push("local.env".into());
    spec.working_dir = Some("/guest checkout".into());
    let compose = Compose::new(spec).unwrap();
    let mut options = UpOptions::default();
    options.detached = true;

    let prepare = || compose.up_invocation(&options, TIMEOUT).unwrap();
    assert!(matches!(prepare().spawn(), Err(Error::InvalidSpec(_))));
    assert!(!fixture.path("calls").exists());
    let invocation = prepare();
    assert!(!home.exists());
    fs::create_dir(&home).unwrap();
    assert!(invocation.status().unwrap().success());
}

#[test]
fn colima_compose_preserves_profile_and_relays_secrets_on_stdin() {
    let fixture = Fixture::new().unwrap();
    let program = fixture.engine("colima", r#"
[ "$1 $2 $3 $4 $5 $6 $7 $8" = 'ssh --profile vm -- sudo -n -u root' ] || exit 90
case " $* " in
  *'nerdctl compose '*' exec -T --interactive=false --env WORKLOAD api command '*) interactive=false ;;
  *'nerdctl compose '*' exec -T --env WORKLOAD api command '*) interactive=true ;;
  *) exit 91 ;;
esac
while [ "$#" -gt 0 ] && [ "$1" != barge-env-relay ]; do shift; done
entry='WORKLOAD=fixture-guest-secret'
frame_size=$(($2 + $3 + 8 + ${#entry} + 1))
python3 -c 'import os,sys; n=int(sys.argv[2]); out=open(sys.argv[1],"wb"); rem=n
while rem>0:
 b=os.read(0,min(65536,rem))
 if not b: break
 out.write(b); rem-=len(b)' "$root/input" "$frame_size"
/usr/bin/grep -aqF "$entry" "$root/input" || exit 92
printf 'executed\n'
if "$interactive"; then
    IFS= read -r line || exit 93
    printf 'stdin=%s\n' "$line"
fi
"#).unwrap();
    let colima = Colima::new(fixture.0.path(), "containerd").with_program(program);
    let mut spec = ComposeSpec::new(
        Nerdctl::colima(colima, "vm").unwrap(),
        "demo",
        vec!["/guest checkout/compose.yml".into()],
    );
    spec.working_dir = Some("/guest checkout".into());
    let compose = Compose::new(spec).unwrap();
    let mut request = ExecSpec::new("api", vec!["command".into()]);
    request.env = BTreeMap::from([("WORKLOAD".into(), "fixture-guest-secret".into())]).into();
    assert_eq!(
        compose.exec(&request, TIMEOUT).unwrap().stdout,
        b"executed\n"
    );
    request.interactive = true;
    let invocation = compose.exec_invocation(&request, TIMEOUT).unwrap();
    let mut running = invocation.with_piped_stdin().spawn().unwrap();
    let mut output = BufReader::new(running.take_stdout().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "executed\n");
    running
        .take_stdin()
        .unwrap()
        .write_all(b"live input\n")
        .unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "stdin=live input\n");
    assert!(running.wait().unwrap().success());

    let mut input = tempfile::tempfile().unwrap();
    input.write_all(b"skip file input\n").unwrap();
    // The workload reads one line and closes stdin while the file has data left.
    input.set_len(4 * 1024 * 1024).unwrap();
    input.seek(SeekFrom::Start(5)).unwrap();
    let output = compose
        .exec_invocation(&request, TIMEOUT)
        .unwrap()
        .with_input(Some(input))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"executed\nstdin=file input\n");
    assert!(!fixture.calls().unwrap().contains("fixture-guest-secret"));
}

#[test]
fn colima_runtime_controls_use_profile_nerdctl_with_file_backed_specs() {
    let fixture = Fixture::new().unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    let program = fixture
        .engine(
            "colima",
            r#"
case "$*" in
  'nerdctl --profile vm -- container inspect '*) /bin/cat "$root/inspect" ;;
  *' exec --user 0 '*|*' stop --time 4 '*|*' rm '*) ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let colima = Colima::new(fixture.0.path(), "containerd").with_program(program);
    let mut spec = ComposeSpec::new(
        Nerdctl::colima(colima, "vm").unwrap(),
        "demo",
        vec!["compose.yml".into()],
    );
    spec.working_dir = Some(fixture.0.path().to_path_buf());
    spec.env = BTreeMap::from([("INTERPOLATION".into(), "fixture-value".into())]).into();
    let compose = Compose::new(spec).unwrap();

    compose.stop_exec_group(ID, 321, TIMEOUT).unwrap();
    compose.remove_retained_container(ID, 4, TIMEOUT).unwrap();

    let calls = fixture.calls().unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("nerdctl --profile vm -- "))
            .count(),
        5
    );
    assert!(!calls.lines().any(|line| line.starts_with("ssh ")));
    assert!(calls.contains("container inspect"));
    assert!(calls.contains("exec --user 0"));
    assert!(calls.contains("stop --time 4"));
    assert!(calls.contains(" rm "));
    assert!(!calls.contains("fixture-value"));
}

#[test]
fn colima_interactive_input_prefix_respects_the_deadline() {
    let fixture = Fixture::new().unwrap();
    let program = fixture.engine("colima", "exec /bin/sleep 30").unwrap();
    let colima = Colima::new(fixture.0.path(), "containerd").with_program(program);
    let spec = ComposeSpec::new(
        Nerdctl::colima(colima, "vm").unwrap(),
        "demo",
        vec!["compose.yml".into()],
    );
    let compose = Compose::new(spec).unwrap();
    let mut request = ExecSpec::new("api", vec!["command".into()]);
    request.interactive = true;
    request.env = BTreeMap::from([("WORKLOAD".into(), "x".repeat(256 * 1024))]).into();
    let invocation = compose
        .exec_invocation(&request, Duration::from_millis(200))
        .unwrap();
    assert!(matches!(
        invocation.with_piped_stdin().spawn(),
        Err(Error::Deadline("compose exec"))
    ));
}

#[test]
fn colima_exec_stops_streaming_regular_file_input_at_the_deadline() {
    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine(
            "colima",
            r#"
while [ "$#" -gt 0 ] && [ "$1" != barge-env-relay ]; do shift; done
entry='WORKLOAD=fixture-guest-secret'
frame_size=$(($2 + $3 + 8 + ${#entry} + 1))
python3 -c 'import os,sys; n=int(sys.argv[2]); out=open(sys.argv[1],"wb"); rem=n
while rem>0:
 b=os.read(0,min(65536,rem))
 if not b: break
 out.write(b); rem-=len(b)' "$root/input" "$frame_size"
/usr/bin/grep -aqF "$entry" "$root/input" || exit 90
printf 'ready\n'
exec /bin/sleep 30
"#,
        )
        .unwrap();
    let colima = Colima::new(fixture.0.path(), "containerd").with_program(program);
    let spec = ComposeSpec::new(
        Nerdctl::colima(colima, "vm").unwrap(),
        "demo",
        vec!["compose.yml".into()],
    );
    let compose = Compose::new(spec).unwrap();
    let mut request = ExecSpec::new("api", vec!["command".into()]);
    request.interactive = true;
    request.env = BTreeMap::from([("WORKLOAD".into(), "fixture-guest-secret".into())]).into();
    let input = tempfile::tempfile().unwrap();
    let input_len = 32 * 1024 * 1024;
    input.set_len(input_len).unwrap();
    let mut cursor = input.try_clone().unwrap();
    let invocation = compose
        .exec_invocation(&request, Duration::from_secs(2))
        .unwrap();

    let started = Instant::now();
    let mut running = invocation.with_input(Some(input)).spawn().unwrap();
    let mut ready = String::new();
    BufReader::new(running.take_stdout().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready, "ready\n");
    assert!(matches!(
        running.wait(),
        Err(Error::Deadline("compose exec"))
    ));
    assert!(started.elapsed() < TIMEOUT);
    // A clone shares the input file offset. Eager staging would have read it
    // all before the client started, even though it never read past the frame.
    assert!(cursor.stream_position().unwrap() < input_len);
}

#[test]
fn colima_exec_reports_a_failed_stdin_reader_on_a_late_wait() {
    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine(
            "colima",
            r#"
while [ "$#" -gt 0 ] && [ "$1" != barge-env-relay ]; do shift; done
entry='WORKLOAD=fixture-guest-secret'
frame_size=$(($2 + $3 + 8 + ${#entry} + 1))
python3 -c 'import os,sys; n=int(sys.argv[2]); out=open(sys.argv[1],"wb"); rem=n
while rem>0:
 b=os.read(0,min(65536,rem))
 if not b: break
 out.write(b); rem-=len(b)' "$root/input" "$frame_size"
/usr/bin/grep -aqF "$entry" "$root/input" || exit 90
if IFS= read -r unexpected; then exit 91; fi
printf 'accepted EOF\n'
"#,
        )
        .unwrap();
    let colima = Colima::new(fixture.0.path(), "containerd").with_program(program);
    let spec = ComposeSpec::new(
        Nerdctl::colima(colima, "vm").unwrap(),
        "demo",
        vec!["compose.yml".into()],
    );
    let compose = Compose::new(spec).unwrap();
    let mut request = ExecSpec::new("api", vec!["command".into()]);
    request.interactive = true;
    request.env = BTreeMap::from([("WORKLOAD".into(), "fixture-guest-secret".into())]).into();
    let timeout = Duration::from_secs(2);
    let invocation = compose.exec_invocation(&request, timeout).unwrap();
    // A directory descriptor forces a real EISDIR read error in `/bin/cat` on
    // both macOS and Linux (whereas an empty write-only file can return EOF on
    // Linux cat implementations that short-circuit zero-length regular files).
    let input = fs::File::open(fixture.0.path()).unwrap();
    let started = Instant::now();
    let mut running = invocation.with_input(Some(input)).spawn().unwrap();
    let mut output = String::new();
    running
        .take_stdout()
        .unwrap()
        .read_to_string(&mut output)
        .unwrap();
    assert_eq!(output, "accepted EOF\n");
    assert!(started.elapsed() < timeout);

    // Wait past the deadline only after the client has closed stdout.
    std::thread::sleep(timeout);
    let error = running.wait().unwrap_err();
    assert!(
        matches!(&error, Error::Io { operation: "compose exec", source }
        if source.to_string() == "could not stream transport input")
    );
    assert!(!format!("{error:?} {error}").contains("fixture-guest-secret"));
}

#[test]
fn classifies_docker_and_nerdctl_steps_without_promoting_application_logs() {
    for (line, expected, subject) in [
        (
            "\u{1b}[32m✔ Container demo-api-1 Started\u{1b}[0m",
            ProgressKind::Started,
            "demo-api-1",
        ),
        (
            "Image registry.example/db:16 Pulled.",
            ProgressKind::Pulled,
            "registry.example/db:16",
        ),
        (
            "time=\"2026-12-03T00:00:00Z\" level=info msg=\"Re-creating container demo_api_1\"",
            ProgressKind::Recreating,
            "demo_api_1",
        ),
        (
            "time=\"2026-12-03T00:00:00Z\" level=info msg=\"Ensuring image postgres:16\"",
            ProgressKind::EnsuringImage,
            "postgres:16",
        ),
        (
            "INFO[0000] Stopping container demo_api_1",
            ProgressKind::Stopping,
            "demo_api_1",
        ),
        (
            "Container demo-api-1 Created",
            ProgressKind::Created,
            "demo-api-1",
        ),
        ("demo-api-1 Removed", ProgressKind::Removed, "demo-api-1"),
    ] {
        let event = parse_progress(line).unwrap();
        assert_eq!(event.kind, expected);
        assert_eq!(event.subject, subject);
    }
    for line in [
        "",
        "Network demo_default Created",
        "Volume demo_data Removed",
        "api-1 | Container wrong Started",
        "time=\"x\" level=warning msg=\"Stopping container demo-api-1\"",
        "#1 Runtime command Started",
    ] {
        assert!(parse_progress(line).is_none(), "{line}");
    }
    assert!(ProgressKind::Removed.is_final());
    assert!(ProgressKind::Removed.is_teardown());
    assert!(!ProgressKind::Stopped.is_final());
}

#[test]
fn nerdctl_retries_only_a_verified_owned_name_store_conflict() {
    for (project, state, claimed_name, should_retry) in [
        ("demo", "exited", "demo-api-1", true),
        ("foreign", "exited", "demo-api-1", false),
        ("demo", "running", "demo-api-1", true),
        ("demo", "running", "someone-else", false),
    ] {
        let fixture = Fixture::new().unwrap();
        fixture.inspect_row(ID, project, state).unwrap();
        fixture.write("id", ID).unwrap();
        fixture.write("claimed-name", claimed_name).unwrap();
        let program = fixture
            .engine(
                "nerdctl",
                r#"
id=$(/bin/cat "$root/id")
case "$*" in
  *' up')
    if [ ! -f "$root/reclaimed" ]; then
      printf 'name "%s" is already used by ID "%s"\n' "$(/bin/cat "$root/claimed-name")" "$id" >&2
      exit 1
    fi
    ;;
  "container inspect $id") /bin/cat "$root/inspect" ;;
  "stop --time 10 $id") : > "$root/stopped" ;;
  "rm $id") : > "$root/reclaimed" ;;
  *) exit 90 ;;
esac
"#,
            )
            .unwrap();
        let compose = Compose::new(ComposeSpec::new(
            Nerdctl::direct().with_program(program),
            "demo",
            vec!["compose.yml".into()],
        ))
        .unwrap();
        assert_eq!(
            compose.up(&UpOptions::default(), TIMEOUT, |_| {}).is_ok(),
            should_retry
        );
        assert_eq!(fixture.path("reclaimed").exists(), should_retry);
        assert_eq!(
            fixture.path("stopped").exists(),
            should_retry && state == "running"
        );
        assert_eq!(
            fixture
                .calls()
                .unwrap()
                .lines()
                .filter(|line| line.ends_with(" up"))
                .count(),
            if should_retry { 2 } else { 1 }
        );
    }
}

#[test]
fn managed_stop_checks_state_after_success_failure_and_deadline() {
    for (mode, expected) in [
        ("graceful", StopOutcome::Graceful),
        ("warned", StopOutcome::Fallback),
        ("failed", StopOutcome::Fallback),
        ("hung", StopOutcome::Fallback),
    ] {
        let fixture = Fixture::new().unwrap();
        // Supply scenario inputs when building the engine. The graceful
        // stop's short budget should cover the stop, not extra fixture reads.
        let body = format!(
            "id='{ID}'\nmode='{mode}'\n{}",
            r#"
case "$*" in
  'ps --all --no-trunc --filter label=com.docker.compose.project=demo --format {{.ID}}') printf '%s\n' "$id" ;;
  "container inspect $id")
    state=running running=true
    if [ -e "$root/stopped" ]; then state=exited running=false; fi
    printf '[{"Id":"%s","Name":"demo-api-1","State":{"Status":"%s","Running":%s},"Config":{"Labels":{"com.docker.compose.project":"demo","org.example.owner":"test"}}}]\n' "$id" "$state" "$running"
    ;;
  *' stop --timeout=1')
    case "$mode" in
      graceful) : > "$root/stopped" ;;
      warned) printf 'could not stop container\n' >&2 ;;
      failed) exit 7 ;;
      hung) /bin/sleep 30 & wait ;;
      *) exit 90 ;;
    esac
    ;;
  "stop --time 0 $id") : > "$root/stopped" ;;
  *) exit 91 ;;
esac
"#
        );
        let program = fixture.engine("nerdctl", &body).unwrap();
        let mut spec = ComposeSpec::new(
            Nerdctl::direct().with_program(program),
            "demo",
            vec!["compose.yml".into()],
        );
        spec.ownership_labels
            .insert("org.example.owner".into(), "test".into());
        let compose = Compose::new(spec).unwrap();
        let options = ManagedStop::new(1, Duration::from_millis(500));
        let started = Instant::now();
        assert_eq!(
            compose.stop_managed(&options, TIMEOUT).unwrap(),
            expected,
            "{mode}"
        );
        assert!(started.elapsed() < TIMEOUT);
        assert!(fixture.path("stopped").exists());
        assert_eq!(
            fixture.calls().unwrap().contains("stop --time 0"),
            expected == StopOutcome::Fallback
        );
        assert!(!fixture.calls().unwrap().contains(" rm "));
    }
}

#[test]
fn managed_stop_refuses_foreign_labels_and_cannot_overrun_outer_deadline() {
    let fixture = Fixture::new().unwrap();
    fixture.write("id", ID).unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    let program = fixture
        .engine(
            "docker",
            r#"
id=$(/bin/cat "$root/id")
case "$*" in
  'ps --all --no-trunc '*)
    if [ -e "$root/hang" ]; then /bin/sleep 30 & wait; fi
    printf '%s\n' "$id"
    ;;
  "container inspect $id") /bin/cat "$root/inspect" ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let mut spec = ComposeSpec::new(
        Docker::new().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    );
    spec.ownership_labels
        .insert("org.example.owner".into(), "foreign".into());
    let compose = Compose::new(spec).unwrap();
    let options = ManagedStop::new(10, TIMEOUT);
    assert!(matches!(
        compose.stop_managed(&options, TIMEOUT),
        Err(Error::InvalidSpec(_))
    ));
    fixture.write("hang", "").unwrap();
    let started = Instant::now();
    assert!(matches!(
        compose.stop_managed(&options, Duration::from_millis(250)),
        Err(Error::Deadline(_))
    ));
    assert!(started.elapsed() < TIMEOUT);
    assert!(!fixture.calls().unwrap().contains("stop --"));
}

#[test]
fn fallback_refuses_to_stop_a_replacement() {
    let fixture = Fixture::new().unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    let replaced = fs::read_to_string(fixture.path("inspect"))
        .unwrap()
        .replace(ID, OTHER_ID);
    fixture.write("inspect-replacement", replaced).unwrap();
    fixture.write("id", ID).unwrap();
    fixture.write("replacement", OTHER_ID).unwrap();
    let program = fixture
        .engine(
            "docker",
            r#"
id=$(/bin/cat "$root/id")
replacement=$(/bin/cat "$root/replacement")
case "$*" in
  'ps --all --no-trunc '*)
    if [ -e "$root/replaced" ]; then printf '%s\n' "$replacement"; else printf '%s\n' "$id"; fi
    ;;
  "container inspect $id") /bin/cat "$root/inspect" ;;
  "container inspect $replacement") /bin/cat "$root/inspect-replacement" ;;
  *' stop --timeout=1') : > "$root/replaced"; exit 1 ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    assert!(matches!(
        compose.stop_managed(&ManagedStop::new(1, TIMEOUT), TIMEOUT),
        Err(Error::InvalidOutput(_))
    ));
    assert!(!fixture.calls().unwrap().contains("stop --time 0"));
}

#[test]
fn retained_cleanup_checks_ownership_and_preserves_volumes_until_explicit_removal() {
    let fixture = Fixture::new().unwrap();
    fixture.write("id", ID).unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    let program = fixture
        .engine(
            "nerdctl",
            r#"
id=$(/bin/cat "$root/id")
case "$*" in
  'ps --all --no-trunc '*) [ -f "$root/container-removed" ] || printf '%s\n' "$id" ;;
  "container inspect $id")
    [ ! -f "$root/container-removed" ] || exit 1
    /bin/cat "$root/inspect"
    ;;
  "stop --time 4 $id") : > "$root/container-stopped" ;;
  "rm $id") [ -f "$root/container-stopped" ] || exit 90; : > "$root/container-removed" ;;
  'volume inspect demo_data')
    [ ! -f "$root/volume-removed" ] || exit 1
    /bin/cat "$root/volume"
    ;;
  'volume ls --quiet') [ -f "$root/volume-removed" ] || printf 'demo_data\n' ;;
  'volume rm demo_data') : > "$root/volume-removed" ;;
  *) exit 91 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Nerdctl::direct().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    compose.remove_retained_container(ID, 4, TIMEOUT).unwrap();
    compose.remove_retained_container(ID, 4, TIMEOUT).unwrap();
    assert!(!fixture.path("volume-removed").exists());
    assert!(matches!(
        compose.remove_retained_container("short", 4, TIMEOUT),
        Err(Error::InvalidSpec(_))
    ));

    fixture
        .write(
            "volume",
            r#"[{"Name":"demo_data","Labels":{"com.docker.compose.project":"foreign"}}]"#,
        )
        .unwrap();
    assert!(matches!(
        compose.remove_retained_volume("demo_data", TIMEOUT),
        Err(Error::InvalidSpec(_))
    ));
    assert!(!fixture.path("volume-removed").exists());
    fixture
        .write(
            "volume",
            r#"[{"Name":"demo_data","Labels":{"com.docker.compose.project":"demo"}}]"#,
        )
        .unwrap();
    compose
        .remove_retained_volume("demo_data", TIMEOUT)
        .unwrap();
    compose
        .remove_retained_volume("demo_data", TIMEOUT)
        .unwrap();
    assert!(fixture.path("volume-removed").exists());
    assert_eq!(
        fixture
            .calls()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("volume rm"))
            .count(),
        1
    );
}

#[test]
fn managed_exec_group_uses_the_owned_full_id_and_accepts_concurrent_removal() {
    let fixture = Fixture::new().unwrap();
    fixture.write("id", ID).unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    let program = fixture
        .engine(
            "docker",
            r#"
id=$(/bin/cat "$root/id")
case " $* " in
  " container inspect $id ") /bin/cat "$root/inspect" ;;
  " exec --user 0 $id sh -c "*" barge-stop 321 /proc ")
    : > "$root/group-stop"
    exit 1
    ;;
  ' ps --all --no-trunc '*) ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    assert!(matches!(
        compose.stop_exec_group(ID, 1, TIMEOUT),
        Err(Error::InvalidSpec(_))
    ));
    compose.stop_exec_group(ID, 321, TIMEOUT).unwrap();
    assert!(fixture.path("group-stop").exists());
}

#[test]
fn managed_exec_group_handles_empty_inspect_using_full_id_ps_ownership() {
    for (mode, expected_success, should_exec, expected_calls) in [
        ("owned", true, true, 4),
        ("absent", true, false, 2),
        ("foreign", false, false, 3),
    ] {
        let fixture = Fixture::new().unwrap();
        fixture.write("mode", mode).unwrap();
        let program = fixture
            .engine(
                "colima",
                r#"
mode=$(/bin/cat "$root/mode")
case "$*" in
  'nerdctl --profile vm -- container inspect '*) printf '[]\n' ;;
  *' ps --all --no-trunc '*)
    case "$*" in
      *'--filter label=com.docker.compose.project=demo'*'--filter label=org.example.owner=test'*)
        [ "$mode" = owned ] && printf '%s\tUp 2 minutes\n' 'c0ffee1234567890c0ffee1234567890c0ffee1234567890c0ffee1234567890'
        :
        ;;
      *)
        [ "$mode" != absent ] && printf '%s\tUp 2 minutes\n' 'c0ffee1234567890c0ffee1234567890c0ffee1234567890c0ffee1234567890'
        :
        ;;
    esac
    ;;
  *' exec --user 0 '*) : > "$root/group-stop" ;;
  *) exit 90 ;;
esac
"#,
            )
            .unwrap();
        let colima = Colima::new(fixture.0.path(), "containerd").with_program(program);
        let mut spec = ComposeSpec::new(
            Nerdctl::colima(colima, "vm").unwrap(),
            "demo",
            vec!["compose.yml".into()],
        );
        spec.ownership_labels
            .insert("org.example.owner".into(), "test".into());
        let compose = Compose::new(spec).unwrap();

        let result = compose.stop_exec_group(ID, 321, TIMEOUT);
        assert_eq!(result.is_ok(), expected_success, "{mode}: {result:?}");
        if mode == "foreign" {
            assert!(matches!(result, Err(Error::InvalidSpec(_))));
        }
        assert_eq!(fixture.path("group-stop").exists(), should_exec, "{mode}");
        let calls = fixture.calls().unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|line| line.starts_with("nerdctl --profile vm -- "))
                .count(),
            expected_calls,
            "{mode}: {calls}"
        );
        assert!(!calls.lines().any(|line| line.starts_with("ssh ")));
        if mode == "owned" {
            assert!(calls.contains(&format!("exec --user 0 {ID} sh -c")));
        } else {
            assert!(!calls.contains(" exec --user 0 "));
        }
    }
}

#[test]
fn managed_exec_group_escalates_using_ps_when_procfs_is_unavailable() {
    let fixture = Fixture::new().unwrap();
    fixture.write("id", ID).unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    let program = fixture
        .engine(
            "docker",
            r#"
case "$1 $2" in
  'container inspect') /bin/cat "$root/inspect" ;;
  'exec --user')
    shift 4
    [ "$6" = /proc ] || exit 91
    exec "$1" "$2" "$3" "$4" "$5" "$root/no-proc"
    ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    let mut member = Command::new("/bin/sh")
        .args(["-c", "trap '' TERM; printf R; exec /bin/sleep 30"])
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0];
    let readiness = member.stdout.take().unwrap().read_exact(&mut ready);
    let outcome =
        readiness.map(|()| compose.stop_exec_group(ID, member.id(), Duration::from_secs(10)));
    if !matches!(outcome, Ok(Ok(()))) {
        let _ = member.kill();
    }
    let status = member.wait().unwrap();
    assert_eq!(ready, *b"R");
    outcome.unwrap().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}

#[test]
fn expired_up_budget_never_starts_an_engine() {
    let fixture = Fixture::new().unwrap();
    let program = fixture.engine("docker", "exit 99").unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Docker::new().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    assert!(matches!(
        compose.up(&UpOptions::default(), Duration::ZERO, |_| {}),
        Err(Error::Deadline(_))
    ));
    assert!(!fixture.path("calls").exists());
}

#[test]
fn environment_compose_preserve_and_exact_resource_removal_use_the_engine_dialect() {
    use barge_containers::environment::{
        ApplyMode, ComposeBackend, EnvironmentBackend, ResourceKind,
    };

    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine(
            "nerdctl",
            r#"
case "$*" in
  'ps --all --no-trunc --filter label=com.docker.compose.project=demo --format {{.ID}}')
    printf '%s\n' 'c0ffee1234567890c0ffee1234567890c0ffee1234567890c0ffee1234567890' ;;
  'container inspect '*) /bin/cat "$root/inspect" ;;
  'network ls --filter label=com.docker.compose.project=demo --format {{.Name}}')
    printf '%s\n' 'demo-default' ;;
  'network inspect '*) /bin/cat "$root/network" ;;
  'network rm ba5eba1112345678ba5eba1112345678ba5eba1112345678ba5eba1112345678') ;;
  'volume ls --filter label=com.docker.compose.project=demo --quiet') ;;
  *' up --detach --no-recreate') ;;
  *) exit 91 ;;
esac
"#,
        )
        .unwrap();
    fixture.inspect_row(ID, "demo", "running").unwrap();
    fixture
        .write(
            "network",
            json!([{"Id": OTHER_ID, "Name": "demo-default", "Labels": {"com.docker.compose.project":"demo"}}]).to_string(),
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Nerdctl::direct().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    let mut up = UpOptions::default();
    up.detached = true;
    let backend = ComposeBackend::new(compose, "default", "caller", up, 2, &|_| {}).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let rows = backend.inventory("demo", deadline).unwrap();
    assert_eq!(rows.len(), 2);
    let network = rows
        .iter()
        .find(|row| row.kind == ResourceKind::Network)
        .unwrap();
    assert_eq!(network.id, OTHER_ID);

    backend
        .apply("demo", ApplyMode::Preserve, deadline)
        .unwrap();
    let mut changed = network.clone();
    changed
        .labels
        .insert("org.example.owner".to_owned(), "different".to_owned());
    assert!(backend.remove(&changed, deadline).is_err());
    backend.remove(network, deadline).unwrap();
    let calls = fixture.calls().unwrap();
    assert!(calls.contains("network inspect demo-default"));
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("network rm "))
            .count(),
        1
    );
}

#[test]
fn environment_compose_requires_the_recorded_docker_context() {
    use barge_containers::environment::ComposeBackend;

    let mut up = UpOptions::default();
    up.detached = true;
    let model = |engine| Compose::new(ComposeSpec::new(engine, "demo", vec!["compose.yml".into()]));
    let progress = |_| {};
    assert!(ComposeBackend::new(
        model(Docker::new()).unwrap(),
        "default",
        "caller",
        up.clone(),
        2,
        &progress
    )
    .is_err());
    assert!(ComposeBackend::new(
        model(Docker::new().with_context("one")).unwrap(),
        "other",
        "caller",
        up.clone(),
        2,
        &progress
    )
    .is_err());
    assert!(ComposeBackend::new(
        model(Docker::new().with_context("one")).unwrap(),
        "one",
        "caller",
        up,
        2,
        &progress
    )
    .is_ok());
}

#[test]
fn nerdctl_environment_apply_leaves_late_name_conflicts_for_reconciliation() {
    use barge_containers::environment::{ApplyMode, ComposeBackend, EnvironmentBackend};

    let fixture = Fixture::new().unwrap();
    fixture.inspect_row(ID, "demo", "exited").unwrap();
    fixture.write("id", ID).unwrap();
    let program = fixture
        .engine(
            "nerdctl",
            r#"
id=$(/bin/cat "$root/id")
case "$*" in
  *' up --detach'|*' up --detach --no-recreate')
    printf 'name "demo-api-1" is already used by ID "%s"\n' "$id" >&2
    exit 1
    ;;
  "container inspect $id") /bin/cat "$root/inspect" ;;
  "rm $id") : > "$root/removed" ;;
  *) exit 90 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Nerdctl::direct().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();
    let mut up = UpOptions::default();
    up.detached = true;
    let backend = ComposeBackend::new(compose, "default", "caller", up, 2, &|_| {}).unwrap();

    for mode in [ApplyMode::Preserve, ApplyMode::Recreate] {
        assert!(matches!(
            backend.apply("demo", mode, Instant::now() + TIMEOUT),
            Err(Error::Failed { status, .. }) if status.code() == Some(1)
        ));
    }
    let calls = fixture.calls().unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");
    assert!(!fixture.path("removed").exists());
}

#[test]
fn list_retained_volumes_preserves_inspection_uncertainty_as_errors() {
    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine(
            "nerdctl",
            r#"
case "$*" in
  'volume ls --quiet')
    /bin/cat "$root/volumes"
    ;;
  'volume inspect '*)
    name="${3}"
    mode=$(/bin/cat "$root/mode-$name" 2>/dev/null || printf 'ok')
    case "$mode" in
      vanish)
        printf 'demo_data\n' > "$root/volumes"
        exit 1
        ;;
      fail)
        exit 1
        ;;
      malformed)
        printf '{not-json'
        ;;
      empty)
        printf '[]'
        ;;
      wrong-name)
        printf '[{"Name":"other_name","Labels":{"com.docker.compose.project":"demo"}}]'
        ;;
      ok)
        /bin/cat "$root/inspect-$name"
        ;;
      *) exit 92 ;;
    esac
    ;;
  *) exit 91 ;;
esac
"#,
        )
        .unwrap();
    let compose = Compose::new(ComposeSpec::new(
        Nerdctl::direct().with_program(program),
        "demo",
        vec!["compose.yml".into()],
    ))
    .unwrap();

    // Owned volume, foreign volume, unlabeled volume, and a concurrently
    // disappearing volume: only the owned volume is returned.
    fixture
        .write("volumes", "demo_data\nforeign_data\nunlabeled\ngone_vol\n")
        .unwrap();
    fixture
        .write(
            "inspect-demo_data",
            r#"[{"Name":"demo_data","Labels":{"com.docker.compose.project":"demo"}}]"#,
        )
        .unwrap();
    fixture
        .write(
            "inspect-foreign_data",
            r#"[{"Name":"foreign_data","Labels":{"com.docker.compose.project":"other"}}]"#,
        )
        .unwrap();
    fixture
        .write(
            "inspect-unlabeled",
            r#"[{"Name":"unlabeled","Labels":null}]"#,
        )
        .unwrap();
    fixture.write("mode-gone_vol", "vanish").unwrap();
    assert_eq!(
        compose.list_retained_volumes(TIMEOUT).unwrap(),
        vec!["demo_data".to_string()]
    );

    // Inspection failure while the volume is still listed must fail.
    fixture.write("volumes", "demo_data\n").unwrap();
    fixture.write("mode-demo_data", "fail").unwrap();
    assert!(matches!(
        compose.list_retained_volumes(TIMEOUT),
        Err(Error::Failed { status, .. }) if status.code() == Some(1)
    ));

    // Malformed JSON must fail.
    fixture.write("mode-demo_data", "malformed").unwrap();
    assert!(matches!(
        compose.list_retained_volumes(TIMEOUT),
        Err(Error::InvalidOutput(_))
    ));

    // Empty inspect array must fail.
    fixture.write("mode-demo_data", "empty").unwrap();
    assert!(matches!(
        compose.list_retained_volumes(TIMEOUT),
        Err(Error::InvalidOutput(_))
    ));

    // Mismatched volume name must fail.
    fixture.write("mode-demo_data", "wrong-name").unwrap();
    assert!(matches!(
        compose.list_retained_volumes(TIMEOUT),
        Err(Error::InvalidOutput(_))
    ));

    // Once inspection recovers, the owned volume is returned cleanly.
    fixture.write("mode-demo_data", "ok").unwrap();
    assert_eq!(
        compose.list_retained_volumes(TIMEOUT).unwrap(),
        vec!["demo_data".to_string()]
    );
}

#[test]
fn relative_compose_inputs_use_caller_directory_for_all_engines() {
    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine("engine", "[ \"$PWD\" = / ] || exit 90")
        .unwrap();
    let cwd = std::env::current_dir().unwrap();
    let targets: Vec<barge_containers::compose::ComposeTarget> = vec![
        Docker::new().with_program(&program).into(),
        Nerdctl::direct().with_program(&program).into(),
        Nerdctl::colima(
            Colima::new(fixture.0.path(), "containerd").with_program(&program),
            "vm",
        )
        .unwrap()
        .into(),
    ];
    for target in targets {
        let mut spec = ComposeSpec::new(target, "demo", vec!["subdir/compose.yml".into()]);
        spec.env_files.push("config/local.env".into());
        let compose = Compose::new(spec).unwrap();
        compose.up(&UpOptions::default(), TIMEOUT, |_| {}).unwrap();
    }
    let calls = fixture.calls().unwrap();
    let expected = format!(
        "--file {} --env-file {}",
        cwd.join("subdir/compose.yml").display(),
        cwd.join("config/local.env").display()
    );
    assert_eq!(calls.lines().count(), 3);
    assert!(
        calls.lines().all(|line| line.contains(&expected)),
        "{calls}"
    );
}

#[test]
fn explicit_project_directory_is_retained_for_subdirectory_compose_file() {
    let fixture = Fixture::new().unwrap();
    let program = fixture
        .engine("docker", "[ \"$PWD\" = / ] || exit 90")
        .unwrap();
    let mut spec = ComposeSpec::new(
        Docker::new().with_program(program),
        "demo",
        vec!["subdir/compose.yml".into()],
    );
    spec.working_dir = Some(fixture.0.path().to_owned());
    let compose = Compose::new(spec).unwrap();
    compose.up(&UpOptions::default(), TIMEOUT, |_| {}).unwrap();
    let calls = fixture.calls().unwrap();
    assert!(
        calls.contains(&format!(
            "--project-directory {} --file {}",
            fixture.0.path().display(),
            fixture.path("subdir/compose.yml").display()
        )),
        "{calls}"
    );
}
