use super::*;
use crate::colima::{GibRange, ManagedProfile};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::SystemTime;

const PROFILE: &str = "dev";
const TIMEOUT: Duration = Duration::from_secs(30);

fn managed(name: &str) -> ManagedProfile {
    ManagedProfile {
        name: name.to_owned(),
        cpu: None,
        memory_gib: GibRange::new(4, 32),
        swap_gib: GibRange::new(4, 16),
        default_disk_gib: 100,
        configured_disk_gib: None,
        swap_marker: "# managed-swap".to_owned(),
        mounts: None,
    }
}

/// A private fake `colima`. It appends each argument to `{log}`, one per line
/// with a blank line closing each invocation, then prints the given counts.
fn fake_colima(dir: &std::path::Path, counts: &str) -> (PathBuf, PathBuf) {
    let log = dir.join("commands");
    let program = dir.join("colima");
    let body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nprintf '\\n' >> '{}'\nprintf '{counts}'\n",
        log.display(),
        log.display(),
    );
    fs::write(&program, body).expect("write fake colima");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("fake colima mode");
    (program, log)
}

fn handle(program: &std::path::Path, lima: &std::path::Path) -> Colima {
    Colima::new(lima.join("home"), "containerd")
        .with_program(program)
        .with_lima_home(lima)
        .with_managed(managed(PROFILE))
        .expect("managed profile")
}

#[test]
fn prune_script_deletes_only_the_exact_pattern_older_than_ten_minutes() {
    let fixture = tempfile::tempdir().expect("fresh private fixture");
    let root = fixture.path().join("task-root");
    let stale = root.join("default/container/health-check-old.pid");
    let fresh = root.join("default/container/health-check-new.pid");
    let wrong_name = root.join("default/container/other.pid");
    let shallow = root.join("default/health-check-shallow.pid");
    let deep = root.join("default/container/nested/health-check-deep.pid");
    for path in [&stale, &fresh, &wrong_name, &shallow, &deep] {
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("mkdir fixture");
        fs::write(path, "1").expect("write fixture file");
    }
    let stale_time = SystemTime::now() - Duration::from_secs(60 * 60);
    for path in [&stale, &wrong_name, &shallow, &deep] {
        fs::File::options()
            .write(true)
            .open(path)
            .expect("open fixture file")
            .set_modified(stale_time)
            .expect("age fixture file");
    }

    let script = prune_script_for(&root.display().to_string());
    let output = Command::new("sh")
        .arg("-c")
        .arg(&script)
        .output()
        .expect("run the prune script");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Two candidates sat directly in a task directory; only the stale one went.
    assert_eq!(
        parse_prune(&stdout),
        Some(HealthCheckPidFilePrune {
            before: 2,
            after: 1
        }),
        "{stdout}"
    );
    assert!(!stale.exists(), "{stdout}");
    for survivor in [&fresh, &wrong_name, &shallow, &deep] {
        assert!(
            survivor.exists(),
            "{} must survive the prune: {stdout}",
            survivor.display()
        );
    }
}

#[test]
fn prune_runs_through_the_colima_ssh_adapter() {
    let dir = tempfile::tempdir().expect("fresh private fixture");
    let (program, log) = fake_colima(dir.path(), "before 269091\\nafter 907\\n");
    let colima = handle(&program, dir.path());

    colima
        .prune_health_check_pidfiles_for_os("macos", PROFILE, dir.path(), TIMEOUT)
        .expect("the prune runs");

    let commands = fs::read_to_string(&log).expect("fake adapter receipt");
    let lines: Vec<&str> = commands.lines().filter(|line| !line.is_empty()).collect();
    // The adapter issues exactly one bounded call: `colima ssh --profile <p>
    // -- sudo -n sh -c <script>`, for the prune of the task root. Nothing else may
    // run, and the script holds the only deletion.
    let expected_script = prune_script_for(HEALTHCHECK_TASK_ROOT);
    assert_eq!(
        lines,
        vec![
            "ssh",
            "--profile",
            PROFILE,
            "--",
            "sudo",
            "-n",
            "sh",
            "-c",
            expected_script.as_str(),
        ]
    );
    assert_eq!(
        commands.matches("-delete").count(),
        1,
        "one deletion, no retries of it"
    );
    assert!(!commands.contains(" rm "), "no rm: {commands}");
}

#[test]
fn prune_reports_counts_through_the_adapter() {
    let dir = tempfile::tempdir().expect("fresh private fixture");
    let (program, _log) = fake_colima(dir.path(), "before 269091\\nafter 907\\n");
    let colima = handle(&program, dir.path());

    let prune = colima
        .prune_health_check_pidfiles_for_os("macos", PROFILE, dir.path(), TIMEOUT)
        .expect("the prune runs");

    assert_eq!(
        prune,
        HealthCheckPidFilePrune {
            before: 269_091,
            after: 907,
        }
    );
    assert_eq!(prune.deleted(), 268_184);
    assert_eq!(
        prune.summary(),
        "removed 268184 stale nerdctl health-check pid file(s); 907 remain"
    );
}

#[test]
fn a_partial_prune_report_is_not_evidence() {
    assert!(parse_prune("before 10\n").is_none());
    assert!(parse_prune("garbage\n").is_none());
}

#[test]
fn prune_counts_are_before_minus_after() {
    let prune = parse_prune("before 269091\nafter 907\n").expect("complete prune report");
    assert_eq!(
        prune,
        HealthCheckPidFilePrune {
            before: 269_091,
            after: 907,
        }
    );
    assert_eq!(prune.deleted(), 268_184);

    // A concurrent health check may add a file the prune must keep: the count
    // never goes negative.
    let concurrent = HealthCheckPidFilePrune {
        before: 5,
        after: 6,
    };
    assert_eq!(concurrent.deleted(), 0);
}

#[test]
fn undeclared_profile_is_refused_without_spawning() {
    let dir = tempfile::tempdir().expect("fresh private fixture");
    let (program, log) = fake_colima(dir.path(), "before 1\\nafter 0\\n");
    let colima = handle(&program, dir.path());

    let error = colima
        .prune_health_check_pidfiles_for_os("macos", "other", dir.path(), TIMEOUT)
        .expect_err("only a declared profile's guest is pruned");

    assert!(matches!(error, ColimaError::Refused { .. }));
    assert!(!log.exists(), "no colima process may start");
}
