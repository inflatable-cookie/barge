use super::*;
use crate::colima::{GibRange, ManagedProfile};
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
fn failing_cache_drop_is_observed_and_never_fails_the_teardown() {
    let fixture = fixture(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{log}'\nif [ \"$1\" = ssh ]; then exit 7; fi\nexit 0\n",
    );

    let output = fixture
        .colima
        .drop_virtiofs_dentry_caches_for_os("macos", PROFILE, Duration::from_secs(5))
        .expect("a non-zero exit is an observed output, not an error");
    assert_eq!(output.status.code(), Some(7));

    // The teardown path ignores the failed drop. With no disk for the
    // profile, nothing survives to warn about.
    let warnings = fixture
        .colima
        .release_virtiofs_references_after_teardown(PROFILE, &fixture.root);
    assert!(warnings.is_empty(), "{warnings:?}");
}
