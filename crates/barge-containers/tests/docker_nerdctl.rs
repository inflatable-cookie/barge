use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use barge_containers::colima::Colima;
use barge_containers::parse::{
    parse_container_rows, parse_container_stats, parse_image_inspect_id, parse_inspected_container,
    parse_strict_project_rows, ContainerHealth, ContainerLifecycle, InspectMode,
};
use barge_containers::{
    BindMount, ContainerFilter, ContainerSpec, Docker, DockerTarget, Engine, Error, MountOption,
    MountSpec, MountSpecError, Nerdctl, Network, ResourceLimits,
};

const BUDGET: Duration = Duration::from_secs(10);
const FULL_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn write_fake_script(dir: &Path, name: &str, body: &str) -> io::Result<PathBuf> {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    Ok(path)
}

#[test]
fn docker_adapter_covers_all_engine_operations_and_context_host_flags() {
    let scratch = tempfile::tempdir().unwrap();
    let log = scratch.path().join("calls.log");
    let script = write_fake_script(
        scratch.path(),
        "fake-docker",
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
# Strip leading --context <v> or --host <v>
if [ "$1" = "--context" ] || [ "$1" = "--host" ]; then
    shift 2
fi
cmd="$1"
shift
case "$cmd" in
    --version)
        echo "Docker version 27.0.0"
        ;;
    run)
        cat /dev/stdin
        ;;
    exec)
        printf 'exec:%s\n' "$*"
        ;;
    wait)
        echo "17"
        ;;
    stop|kill|rm)
        ;;
    ps)
        if printf '%s' "$*" | grep -q 'com.docker.compose.project'; then
            printf 'web-1\tUp 5 seconds (healthy)\t0.0.0.0:8080->80/tcp\tdemo\t/repo\tweb\tfalse\n'
        else
            printf 'web-1\nweb-2\n'
        fi
        ;;
    image)
        if [ "$1" = "inspect" ]; then
            if [ "$2" = "--format" ]; then
                echo "sha256:{FULL_ID}"
            elif [ "$2" = "present:1" ]; then
                printf '[{{"Id":"sha256:{FULL_ID}"}}]\n'
            elif [ "$2" = "daemon-down:1" ]; then
                echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock." >&2
                exit 1
            else
                echo "Error: No such image: $2" >&2
                exit 1
            fi
        fi
        ;;
    inspect)
        printf '[{{"Id":"{FULL_ID}","Name":"/web-1","Image":"sha256:{FULL_ID}","State":{{"Status":"running","Running":true}},"Config":{{"WorkingDir":"/workspace","Image":"present:1","Labels":{{"com.docker.compose.project":"demo","com.docker.compose.service":"web"}}}},"Mounts":[{{"Type":"bind","Source":"/host/repo","Destination":"/workspace"}}]}}]\n'
        ;;
    *)
        exit 99
        ;;
esac"#,
            log.display()
        ),
    )
    .unwrap();

    let docker = Docker::new()
        .with_program(&script)
        .with_target(DockerTarget::parse("desktop-linux"));
    docker.version().unwrap();

    let spec = ContainerSpec {
        image: "present:1".into(),
        name: Some("web.1".into()),
        argv: ["/bin/echo", "hi"].into_iter().map(Into::into).collect(),
        mounts: vec![BindMount {
            source: PathBuf::from("/host/repo"),
            target: PathBuf::from("/workspace"),
            read_only: true,
        }],
        env: BTreeMap::from([("TOKEN".into(), "top-secret-docker-val".into())]).into(),
        user: Some("1000:1000".into()),
        workdir: Some(PathBuf::from("/workspace")),
        network: Network::None,
        labels: BTreeMap::from([("role".into(), "worker".into())]),
        limits: ResourceLimits {
            memory_bytes: Some(512 * 1024 * 1024),
            cpu_percent: Some(150),
            processes: Some(64),
        },
        init: true,
        remove_on_exit: true,
        keep_host_ids: false,
        clear_entrypoint: true,
        disable_selinux_labels: true,
    };
    let run = docker.run(&spec, BUDGET).unwrap();
    let argv: Vec<_> = run.arguments().collect();
    assert_eq!(
        &argv[..2],
        [OsStr::new("--context"), OsStr::new("desktop-linux")]
    );
    assert!(argv.windows(2).any(|w| w == ["--env-file", "/dev/stdin"]));
    assert!(argv
        .windows(2)
        .any(|w| w == ["--volume", "/host/repo:/workspace:ro"]));
    assert!(argv.contains(&OsStr::new("--pull=never")));
    assert!(argv.contains(&OsStr::new("--rm")));
    assert!(argv.contains(&OsStr::new("--init")));
    assert!(argv.contains(&OsStr::new("--network=none")));
    assert!(argv.contains(&OsStr::new("--entrypoint=")));
    assert!(argv.contains(&OsStr::new("--cpus=1.50")));
    // K12: secret value must not appear in argv or Debug formatting.
    assert!(!argv
        .iter()
        .any(|arg| arg.to_string_lossy().contains("top-secret-docker-val")));
    assert!(!format!("{docker:?} {spec:?} {run:?}").contains("top-secret-docker-val"));

    let out = run.output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"TOKEN=top-secret-docker-val\n");

    let exec_out = docker
        .exec(
            "web.1",
            &[OsString::from("echo"), OsString::from("ok")],
            BUDGET,
        )
        .unwrap()
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&exec_out.stdout).trim(),
        "exec:web.1 echo ok"
    );

    assert_eq!(docker.wait("web.1", BUDGET).unwrap(), 17);
    docker.stop("web.1", 5).unwrap();
    docker.kill("web.1").unwrap();
    docker.remove("web.1").unwrap();

    assert_eq!(
        docker.list(ContainerFilter::Name("web.1")).unwrap(),
        vec!["web-1", "web-2"]
    );
    assert_eq!(
        docker
            .list(ContainerFilter::Label {
                key: "role",
                value: "worker",
            })
            .unwrap(),
        vec!["web-1", "web-2"]
    );
    assert!(docker.image_exists("present:1").unwrap());
    assert!(!docker.image_exists("absent:1").unwrap());
    // Daemon down must fail rather than reporting image absent.
    assert!(matches!(
        docker.image_exists("daemon-down:1"),
        Err(Error::Failed {
            operation: "docker image inspect",
            ..
        })
    ));
    assert_eq!(
        docker.image_id("present:1").unwrap(),
        format!("sha256:{FULL_ID}")
    );

    let inspected = docker.inspect("web-1").unwrap();
    assert_eq!(inspected.id, FULL_ID);
    assert_eq!(inspected.name, "web-1");
    assert!(inspected.running);
    assert_eq!(inspected.project.as_deref(), Some("demo"));
    assert_eq!(inspected.service.as_deref(), Some("web"));

    let many = docker.inspect_many(&["web-1"]).unwrap();
    assert_eq!(many.len(), 1);
    assert!(docker.inspect_many(&[]).unwrap().is_empty());

    let rows = docker
        .list_rows(ContainerFilter::Label {
            key: "com.docker.compose.project",
            value: "demo",
        })
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status.lifecycle, ContainerLifecycle::Running);
    assert_eq!(rows[0].status.health, ContainerHealth::Healthy);

    // keep_host_ids is Podman-only.
    let mut bad_spec = spec.clone();
    bad_spec.keep_host_ids = true;
    assert!(matches!(
        docker.run(&bad_spec, BUDGET),
        Err(Error::InvalidSpec(_))
    ));

    // Host target uses --host instead of --context.
    let host_docker = Docker::new()
        .with_program(&script)
        .with_host("unix:///var/run/docker.sock");
    let host_run = host_docker.run(&spec, BUDGET).unwrap();
    let host_argv: Vec<_> = host_run.arguments().collect();
    assert_eq!(
        &host_argv[..2],
        [
            OsStr::new("--host"),
            OsStr::new("unix:///var/run/docker.sock")
        ]
    );

    // Name filter escapes dots so `web.1` matches literally.
    let logged = fs::read_to_string(&log).unwrap();
    assert!(logged.contains("name=^web\\.1$"), "{logged}");
}

#[test]
fn docker_k12_hides_secrets_in_invalid_env_and_control_errors() {
    let scratch = tempfile::tempdir().unwrap();
    let script = write_fake_script(
        scratch.path(),
        "fake-docker",
        r#"printf 'super-secret-stderr' >&2; exit 42"#,
    )
    .unwrap();
    let docker = Docker::new().with_program(&script);
    let err = docker.list(ContainerFilter::Name("app")).unwrap_err();
    assert!(matches!(err, Error::Failed { status, .. } if status.code() == Some(42)));
    assert!(!format!("{err:?} {err}").contains("super-secret-stderr"));

    let invalid = ContainerSpec {
        image: "local/test".into(),
        env: BTreeMap::from([("SECRET".into(), "super-secret-value\ninjected".into())]).into(),
        ..ContainerSpec::default()
    };
    let err = docker.run(&invalid, BUDGET).unwrap_err();
    assert!(!format!("{err:?} {err}").contains("super-secret-value"));
}

#[test]
fn nerdctl_direct_and_colima_backed_adapters_cover_engine_and_quirks() {
    let scratch = tempfile::tempdir().unwrap();
    let colima_home = scratch.path().join("colima-home");
    let lima_home = scratch.path().join("lima-home");
    fs::create_dir_all(&colima_home).unwrap();
    fs::create_dir_all(&lima_home).unwrap();

    let env_log = scratch.path().join("colima-env.log");
    let fake_colima = write_fake_script(
        scratch.path(),
        "fake-colima",
        &format!(
            r#"printf 'COLIMA_HOME=%s\nLIMA_HOME=%s\nARGS=%s\n' "$COLIMA_HOME" "$LIMA_HOME" "$*" > '{}'
# Expect: nerdctl --profile <name> -- <subcmd...>
if [ "$1" != "nerdctl" ] || [ "$2" != "--profile" ] || [ "$4" != "--" ]; then
    exit 90
fi
shift 4
cmd="$1"
shift
case "$cmd" in
    --version) echo "nerdctl version 2.3.1" ;;
    run) cat /dev/stdin ;;
    exec) printf 'nerdctl-exec:%s\n' "$*" ;;
    wait) echo "0" ;;
    stop|kill|rm) ;;
    ps)
        if printf '%s' "$*" | grep -q 'com.docker.compose.project'; then
            printf 'builder-1\tCreated\t\tdemo\t/repo\tbuilder\tfalse\n'
        else
            printf 'builder-1\n'
        fi
        ;;
    image)
        if [ "$1" = "inspect" ]; then
            if [ "$2" = "--format" ]; then
                echo "sha256:{FULL_ID}"
            elif [ "$2" = "local/ok" ]; then
                printf '[{{"Id":"sha256:{FULL_ID}"}}]\n'
            elif [ "$2" = "colima-stopped" ]; then
                echo 'level=fatal msg="colima [profile=work] is not running"' >&2
                exit 1
            else
                exit 1
            fi
        fi
        ;;
    inspect)
        # Emit the exact nerdctl 2.3.1 never-started container shape.
        printf '[{{"Id":"{FULL_ID}","Name":"/builder-1","State":{{"Status":"","Running":false,"Paused":false,"Restarting":false,"Pid":0,"ExitCode":0,"Error":"","StartedAt":"","FinishedAt":""}},"Config":{{"Labels":{{"com.docker.compose.project":"demo","com.docker.compose.service":"builder"}}}},"Mounts":[]}}]\n'
        ;;
    *) exit 91 ;;
esac"#,
            env_log.display()
        ),
    )
    .unwrap();

    let colima = Colima::new(&colima_home, "containerd")
        .with_program(&fake_colima)
        .with_lima_home(&lima_home);
    let nerdctl = Nerdctl::colima(colima, "work").unwrap();
    assert_eq!(nerdctl.colima_profile(), Some("work"));
    assert!(nerdctl.capabilities().can_repair_runtime);
    nerdctl.version().unwrap();

    let spec = ContainerSpec {
        image: "local/ok".into(),
        name: Some("builder-1".into()),
        argv: ["/bin/true"].into_iter().map(Into::into).collect(),
        env: BTreeMap::from([("API_KEY".into(), "colima-secret-xyz".into())]).into(),
        ..ContainerSpec::default()
    };
    let run = nerdctl.run(&spec, BUDGET).unwrap();
    assert_eq!(run.program(), fake_colima.as_os_str());
    let argv: Vec<_> = run.arguments().collect();
    assert_eq!(
        &argv[..5],
        [
            OsStr::new("nerdctl"),
            OsStr::new("--profile"),
            OsStr::new("work"),
            OsStr::new("--"),
            OsStr::new("run"),
        ]
    );
    assert!(argv.windows(2).any(|w| w == ["--env-file", "/dev/stdin"]));
    assert!(!argv
        .iter()
        .any(|arg| arg.to_string_lossy().contains("colima-secret-xyz")));
    assert!(!format!("{nerdctl:?} {spec:?} {run:?}").contains("colima-secret-xyz"));

    let out = run.output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"API_KEY=colima-secret-xyz\n");

    let captured_env = fs::read_to_string(&env_log).unwrap();
    assert!(
        captured_env.contains(&format!("COLIMA_HOME={}", colima_home.display())),
        "{captured_env}"
    );
    assert!(
        captured_env.contains(&format!("LIMA_HOME={}", lima_home.display())),
        "{captured_env}"
    );

    let exec_out = nerdctl
        .exec("builder-1", &[OsString::from("id")], BUDGET)
        .unwrap()
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&exec_out.stdout).trim(),
        "nerdctl-exec:builder-1 id"
    );
    assert_eq!(nerdctl.wait("builder-1", BUDGET).unwrap(), 0);
    nerdctl.stop("builder-1", 3).unwrap();
    nerdctl.kill("builder-1").unwrap();
    nerdctl.remove("builder-1").unwrap();
    assert_eq!(
        nerdctl.list(ContainerFilter::Name("builder-1")).unwrap(),
        vec!["builder-1"]
    );
    assert!(nerdctl.image_exists("local/ok").unwrap());
    assert!(!nerdctl.image_exists("local/missing").unwrap());
    // Stopped Colima VM must return Err(Failed), never Ok(false).
    assert!(matches!(
        nerdctl.image_exists("colima-stopped"),
        Err(Error::Failed {
            operation: "nerdctl image inspect",
            ..
        })
    ));
    assert_eq!(
        nerdctl.image_id("local/ok").unwrap(),
        format!("sha256:{FULL_ID}")
    );

    // Standard inspect rejects nerdctl 2.3.1's empty State.Status; AllowNerdctlNeverStarted accepts it.
    assert!(nerdctl.inspect("builder-1", InspectMode::Standard).is_err());
    let inspected = nerdctl
        .inspect("builder-1", InspectMode::AllowNerdctlNeverStarted)
        .unwrap();
    assert_eq!(inspected.id, FULL_ID);
    assert_eq!(inspected.status, "");
    assert!(!inspected.running);

    let rows = nerdctl
        .list_rows(ContainerFilter::Label {
            key: "com.docker.compose.project",
            value: "demo",
        })
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status.lifecycle, ContainerLifecycle::Created);

    // Missing COLIMA_HOME refuses before running Colima.
    let absent_colima =
        Colima::new(scratch.path().join("does-not-exist"), "containerd").with_program(&fake_colima);
    let absent_nerdctl = Nerdctl::colima(absent_colima, "work").unwrap();
    assert!(matches!(
        absent_nerdctl.run(&spec, BUDGET),
        Err(Error::InvalidSpec(_))
    ));

    // Direct nerdctl with namespace and address flags.
    let direct_script = write_fake_script(scratch.path(), "fake-nerdctl", "exit 0").unwrap();
    let direct = Nerdctl::direct()
        .with_program(&direct_script)
        .with_namespace("k8s.io")
        .with_address("/run/containerd/containerd.sock");
    assert_eq!(direct.colima_profile(), None);
    assert!(!direct.capabilities().can_repair_runtime);
    let direct_run = direct.run(&spec, BUDGET).unwrap();
    let direct_argv: Vec<_> = direct_run.arguments().collect();
    assert_eq!(
        &direct_argv[..4],
        [
            OsStr::new("--namespace"),
            OsStr::new("k8s.io"),
            OsStr::new("--address"),
            OsStr::new("/run/containerd/containerd.sock"),
        ]
    );
}

#[test]
fn public_mount_spec_and_parser_surface_handles_edge_cases() {
    let spec: MountSpec = "/data:/mnt/data:ro,rprivate".parse().unwrap();
    assert!(spec.is_bind());
    assert!(spec.is_read_only());
    assert_eq!(
        spec.options(),
        &[MountOption::ReadOnly, MountOption::RPrivate]
    );
    assert_eq!(
        spec.render_mount_flag(),
        "type=bind,source=/data,target=/mnt/data,readonly,bind-propagation=rprivate"
    );
    assert!(matches!(
        MountSpec::parse("/data:relative"),
        Err(MountSpecError::RelativeTarget)
    ));

    let rows =
        parse_container_rows("app\tUp 3s (health: starting)\t\tdemo\t/repo\tapp\tfalse\n").unwrap();
    assert_eq!(rows[0].status.lifecycle, ContainerLifecycle::Running);
    assert_eq!(rows[0].status.health, ContainerHealth::Starting);
    assert!(!rows[0].status.is_running());

    assert!(parse_strict_project_rows("app\tUp 3s\t\tdemo\t/repo\tapp\tfalse\n", "demo").is_ok());
    assert!(parse_container_stats(r#"{"Name":"app","CPUPerc":"0.5%"}"#).is_ok());
    assert_eq!(
        parse_image_inspect_id(&format!(r#"[{{"Id":"{FULL_ID}"}}]"#)).unwrap(),
        format!("sha256:{FULL_ID}")
    );
    assert!(parse_inspected_container("[]", InspectMode::Standard).is_err());

    // Pin the observed 570-byte two-row nerdctl 2.3.1 label vector through the public API.
    let volume = MountSpec::volume(
        "shared-mariadb-0721de3e-000000-mysql-data",
        "/var/lib/mysql",
    )
    .unwrap();
    let bind = MountSpec::bind(
        "/Users/dev/.barge0/shared-services/barge0-shared-mariadb-0721de3e/4356adb260ed9652c1b4c547fe8d8e0148cdd0fbfcf1293a0c586c9c50f98e67/.barge0/runtime/compose/mysql.conf",
        "/docker-entrypoint-initdb.d/10-extra-databases.sql",
    )
    .unwrap()
    .with_option(MountOption::ReadOnly)
    .unwrap();
    let estimate = barge_containers::nerdctl::estimate_mount_specs_label(&[volume, bind]);
    assert_eq!(estimate.total_bytes, 570);
    assert_eq!(estimate.safety_margin_bytes, 12);
    assert_eq!(estimate.guarded_bytes, 582);
    assert!(estimate.fits());
}
