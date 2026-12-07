use super::*;
use crate::colima::{GibRange, ManagedProfile};
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const PROFILE: &str = "dev";
const DROP_SCRIPT: &str = "cd / && sync && echo 2 > /proc/sys/vm/drop_caches";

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

/// A private home with a fake `colima` program. `{log}` in `body` is replaced
/// by the log path, where the fake records what it was asked to do.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    log: PathBuf,
    colima: Colima,
}

fn fixture(body: &str) -> Fixture {
    let dir = tempfile::tempdir().expect("fixture dir");
    let root = dir.path().canonicalize().expect("canonical fixture");
    let log = root.join("colima-args.log");
    let program = root.join("colima");
    fs::write(&program, body.replace("{log}", &log.display().to_string()))
        .expect("write fake colima");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("fake colima mode");
    let colima = Colima::new(root.join("colima-home"), "containerd")
        .with_host_os("macos")
        .with_program(&program)
        .with_lima_home(root.join("lima"))
        .with_managed(managed(PROFILE))
        .expect("managed profile");
    Fixture {
        _dir: dir,
        root,
        log,
        colima,
    }
}

#[test]
fn drop_helper_invokes_exact_colima_ssh_command() {
    let fixture = fixture("#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\" > '{log}'\nexit 0\n");

    let output = fixture
        .colima
        .drop_virtiofs_dentry_caches_for_os("macos", PROFILE, Duration::from_secs(5))
        .expect("the drop runs");

    assert!(output.status.success());
    let args = fs::read_to_string(&fixture.log).expect("fake arguments");
    assert_eq!(
        args.lines().collect::<Vec<_>>(),
        [
            "/",
            "ssh",
            "--profile",
            PROFILE,
            "--",
            "sudo",
            "-n",
            "sh",
            "-c",
            DROP_SCRIPT,
        ]
    );
}

#[test]
fn non_macos_host_is_a_strict_noop() {
    let fixture = fixture("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{log}'\nexit 0\n");

    let error = fixture
        .colima
        .drop_virtiofs_dentry_caches_for_os("linux", PROFILE, Duration::from_secs(5))
        .expect_err("Colima guests are only driven on macOS");

    assert!(matches!(error, ColimaError::UnsupportedPlatform { .. }));
    assert!(!fixture.log.exists(), "no colima process may start");
}

#[test]
fn undeclared_profile_is_refused_without_spawning() {
    let fixture = fixture("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{log}'\nexit 0\n");

    let error = fixture
        .colima
        .drop_virtiofs_dentry_caches_for_os("macos", "other", Duration::from_secs(5))
        .expect_err("only a declared profile's guest is maintained");

    assert!(matches!(error, ColimaError::Refused { .. }));
    assert!(!fixture.log.exists(), "no colima process may start");
}

#[test]
fn cache_drop_timeout_is_twenty_seconds() {
    assert_eq!(CACHE_DROP_TIMEOUT, Duration::from_secs(20));
}

#[test]
fn release_reports_drop_failure_without_changing_its_warning_api() {
    let fixture = fixture("#!/bin/sh\nprintf '%s\\n' 'permission denied' >&2\nexit 7\n");
    let warnings = fixture
        .colima
        .release_virtiofs_references_after_teardown(PROFILE, &fixture.root);

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("exit code 7"), "{warnings:?}");
    assert!(warnings[0].contains("permission denied"), "{warnings:?}");
}

#[test]
fn failed_cache_drop_reports_exit_stderr_and_surviving_handles() {
    let fixture = fixture("#!/bin/sh\nprintf '%s\\n' 'sudo: permission denied' >&2\nexit 7\n");
    let result =
        fixture
            .colima
            .drop_virtiofs_dentry_caches_for_os("macos", PROFILE, CACHE_DROP_TIMEOUT);
    let warnings = release_warnings_after_drop(
        PROFILE,
        result,
        || vec![handle_warning(4)],
        |_| panic!("a failed cache drop must not start the settle loop"),
        || Duration::ZERO,
        Duration::from_secs(3),
        Duration::from_millis(250),
    );

    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("exit code 7"), "{warnings:?}");
    assert!(
        warnings[0].contains("sudo: permission denied"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("4 open VirtioFS handles"),
        "{warnings:?}"
    );
}

#[test]
fn timed_out_cache_drop_reports_timeout_and_surviving_handles() {
    let fixture = fixture("#!/bin/sh\nsleep 1\n");
    let result = fixture.colima.drop_virtiofs_dentry_caches_for_os(
        "macos",
        PROFILE,
        Duration::from_millis(20),
    );
    assert!(matches!(&result, Err(ColimaError::Timeout { .. })));

    let warnings = release_warnings_after_drop(
        PROFILE,
        result,
        || vec![handle_warning(2)],
        |_| panic!("a timed-out cache drop must not start the settle loop"),
        || Duration::ZERO,
        Duration::from_secs(3),
        Duration::from_millis(250),
    );

    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("timed out after 20ms"), "{warnings:?}");
    assert!(
        warnings[0].contains("stderr excerpt: unavailable"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("2 open VirtioFS handles"),
        "{warnings:?}"
    );
}

#[test]
fn handles_that_clear_during_the_settle_window_produce_no_warning() {
    let fixture = fixture("#!/bin/sh\nexit 0\n");
    let result =
        fixture
            .colima
            .drop_virtiofs_dentry_caches_for_os("macos", PROFILE, CACHE_DROP_TIMEOUT);
    let mut snapshots = [vec![handle_warning(3)], Vec::new()].into_iter();
    let elapsed = Cell::new(Duration::ZERO);
    let warnings = release_warnings_after_drop(
        PROFILE,
        result,
        || snapshots.next().unwrap_or_default(),
        |duration| elapsed.set(elapsed.get() + duration),
        || elapsed.get(),
        Duration::from_secs(3),
        Duration::from_millis(250),
    );

    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn persistent_handles_report_the_final_count_and_a_falling_count() {
    let fixture = fixture("#!/bin/sh\nexit 0\n");
    let result =
        fixture
            .colima
            .drop_virtiofs_dentry_caches_for_os("macos", PROFILE, CACHE_DROP_TIMEOUT);
    let mut snapshots = [
        vec![handle_warning(5)],
        vec![handle_warning(3)],
        vec![handle_warning(3)],
    ]
    .into_iter();
    let elapsed = Cell::new(Duration::ZERO);
    let warnings = release_warnings_after_drop(
        PROFILE,
        result,
        || snapshots.next().expect("handle snapshot"),
        |duration| elapsed.set(elapsed.get() + duration),
        || elapsed.get(),
        Duration::from_millis(600),
        Duration::from_millis(250),
    );

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("3 open VirtioFS handles"),
        "{warnings:?}"
    );
    assert!(warnings[0].contains("fell from 5 to 3"), "{warnings:?}");
}

fn handle_warning(count: usize) -> HandleWarning {
    HandleWarning {
        count,
        message: format!(
            "[warn] Colima profile `{PROFILE}` still has {count} open VirtioFS handles under `/worktree` after teardown."
        ),
    }
}
