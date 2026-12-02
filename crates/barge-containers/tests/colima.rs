#![cfg(target_os = "macos")]

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use barge_containers::colima::{
    Colima, ColimaAdviceMode, ColimaError, ColimaObservation, ColimaProfileMount, GibRange,
    ManagedProfile,
};

const FAKE_COLIMA: &str = r#"#!/bin/sh
set -eu
cd "$COLIMA_HOME"
printf '%s\n' "$*" >> calls
case "$*" in
  'status --profile workspace'|'status --profile personal')
    if [ -f "$3/running" ]; then echo 'colima is running'; else echo 'colima is not running'; exit 1; fi ;;
  'list --json')
    printf '{"name":"workspace","status":"Running","runtime":"containerd","cpus":4,"memory":8589934592,"disk":107374182400}\n' ;;
  'nerdctl --profile workspace -- info'|'nerdctl --profile personal -- info') ;;
  'nerdctl --profile workspace -- ps -q')
    if [ -f workspace/live-container ]; then echo 'live-container-id'; fi ;;
  'ssh --profile workspace -- sudo -n buildctl debug workers'|'ssh --profile personal -- sudo -n buildctl debug workers') ;;
  'ssh --profile workspace -- sudo -n sh -c '*health-check*) printf 'before 4\nafter 1\n' ;;
  'stop --profile workspace') rm -f workspace/running workspace/live-container ;;
  'start --profile workspace --runtime containerd '*) touch workspace/running ;;
  *) exit 71 ;;
esac
"#;

#[test]
fn standalone_colima_lifecycle_adopts_then_merges_when_idle() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().canonicalize().unwrap();
    let workspace = home.join("workspace");
    let personal = home.join("personal");
    let lock_dir = home.join(".legacy-profile-locks");
    let binary = home.join("fake-colima");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&personal).unwrap();
    fs::write(&binary, FAKE_COLIMA).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let original = "# existing config\nmemory: 8\ndisk: 120\nforwardAgent: true\nmountInotify: false\nmounts: [/work:w]\ncustom: keep\n";
    let workspace_config = workspace.join("colima.yaml");
    let personal_config = personal.join("colima.yaml");
    fs::write(&workspace_config, original).unwrap();
    fs::write(&personal_config, "memory: 2\nmountInotify: true\n").unwrap();
    File::create(workspace.join("running")).unwrap();
    File::create(workspace.join("live-container")).unwrap();
    File::create(personal.join("running")).unwrap();

    let mut spec = ManagedProfile::new(
        "workspace",
        GibRange::new(8, 8),
        GibRange::new(4, 4),
        100,
        "# caller-swap",
    );
    spec.cpu = Some(4);
    spec.mounts = Some(vec![ColimaProfileMount {
        location: "/work".into(),
        writable: true,
    }]);
    let colima = Colima::new(&home, "containerd")
        .with_program(binary)
        .with_lock_dir(&lock_dir)
        .with_lima_home(home.join("_lima"))
        .with_start_home(&home)
        .with_host_memory_bytes(32 * 1024 * 1024 * 1024)
        .with_managed(spec)
        .unwrap();
    let mode = ColimaAdviceMode::Interactive;

    // Construct the legacy path and take the lock without using Barge's helpers.
    fs::create_dir_all(&lock_dir).expect("legacy lock directory");
    let legacy = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_dir.join("workspace.lock"))
        .expect("open legacy lock");
    // SAFETY: the test holds this descriptor until after adoption.
    assert_eq!(unsafe { libc::flock(legacy.as_raw_fd(), libc::LOCK_SH) }, 0);
    let (report, guard) = colima
        .ensure_profile_running("workspace", None, mode)
        .unwrap();
    assert!(!report.started);
    assert!(report.warnings.is_empty());
    assert!(guard.is_locked());
    assert_eq!(fs::read_to_string(&workspace_config).unwrap(), original);
    assert_eq!(
        colima.observe("workspace").unwrap(),
        ColimaObservation::Running
    );
    drop(legacy);
    assert!(matches!(
        colima.stop_profile("workspace"),
        Err(ColimaError::Busy { .. })
    ));
    drop(guard);

    let drifted = original.replace("/work:w", "/old:w");
    fs::write(&workspace_config, &drifted).unwrap();
    let (report, guard) = colima
        .ensure_profile_running("workspace", None, mode)
        .unwrap();
    assert!(!report.started);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("mounts that differ")));
    assert_eq!(fs::read_to_string(&workspace_config).unwrap(), drifted);
    assert!(workspace.join("live-container").is_file());
    drop(guard);

    fs::remove_file(workspace.join("live-container")).unwrap();
    let (report, guard) = colima
        .ensure_profile_running("workspace", None, mode)
        .unwrap();
    assert!(!report.started);
    assert!(colima.drift("workspace").is_none());
    let merged = fs::read_to_string(&workspace_config).unwrap();
    assert!(merged.contains("disk: 120") && merged.contains("custom: keep"));
    assert!(merged.contains("# caller-swap"));
    drop(guard);

    let (report, _guard) = colima
        .ensure_profile_running("personal", None, mode)
        .unwrap();
    assert!(!report.started);
    assert!(matches!(
        colima.stop_profile("personal"),
        Err(ColimaError::Refused { .. })
    ));
    assert_eq!(
        fs::read_to_string(&personal_config).unwrap(),
        "memory: 2\nmountInotify: true\n"
    );
    assert!(personal.join("running").is_file());
    let calls = fs::read_to_string(home.join("calls")).unwrap();
    assert!(
        !calls
            .lines()
            .any(|line| line.starts_with("stop ") || line.starts_with("start ")),
        "{calls}"
    );

    let pruned = colima
        .prune_health_check_pidfiles("workspace", &home, Duration::from_secs(2))
        .unwrap();
    assert_eq!(pruned.deleted(), 3);
    colima.stop_profile("workspace").unwrap();
    assert_eq!(
        colima.observe("workspace").unwrap(),
        ColimaObservation::Stopped
    );
    let recovered = colima
        .recover_profile("workspace", mode, &mut |_| {})
        .unwrap();
    assert_eq!(recovered.profile, "workspace");
    assert_eq!(
        colima.observe("workspace").unwrap(),
        ColimaObservation::Running
    );
    colima
        .reset_profile("workspace", mode, &mut |_| {})
        .unwrap();
    assert_eq!(
        colima.observe("workspace").unwrap(),
        ColimaObservation::Stopped
    );
}
