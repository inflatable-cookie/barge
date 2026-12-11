#![cfg(feature = "testing")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use barge_containers::colima::{
    colima_profile_force_stop_advice_for, colima_profile_recovery_advice,
    ssh_agent_bring_up_decision_for, Colima, ColimaAdviceMode, ColimaError,
    ColimaObservationDetail, ColimaRecoveryPhase, GibRange, ManagedProfile, SshAgentSocketHealth,
    SshAgentSocketOutcome, SshAgentSymlinkRepair,
};

#[test]
fn fake_runner_lifecycle_and_diagnostics_are_portable() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("new-home");
    let program = root.path().join("colima");
    fs::write(&program, r##"#!/bin/sh
set -eu
case "$1" in
  status)
    if [ -f "$COLIMA_HOME/large" ]; then head -c 20000 /dev/zero | tr '\000' x >&2; exit 4; fi
    if [ -f "$COLIMA_HOME/unavailable" ]; then printf 'probe\001 failed\n' >&2; exit 4; fi
    if [ -f "$COLIMA_HOME/workspace/running" ]; then echo 'colima is running'; else echo 'colima is not running'; exit 1; fi ;;
  list) if [ -f "$COLIMA_HOME/low-memory" ]; then printf '{"name":"workspace","status":"Running","runtime":"containerd","cpus":4,"memory":1073741824,"disk":107374182400}\n'; exit 0; fi; printf '{"name":"workspace","status":"Stopped","runtime":"containerd","cpus":4,"memory":8589934592,"disk":107374182400}\n' ;;
  start) touch "$COLIMA_HOME/workspace/running" ;;
  stop) if [ -f "$COLIMA_HOME/fail" ]; then printf 'out\001put'; printf 'error detail' >&2; exit 9; fi; rm -f "$COLIMA_HOME/workspace/running" ;;
  nerdctl) : ;;
  ssh) case "$*" in *health-check*) printf 'before 4\nafter 1\n' ;; *readlink*) echo healthy ;; *) : ;; esac ;;
esac
"##).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let spec = ManagedProfile::new(
        "workspace",
        GibRange::new(4, 4),
        GibRange::new(4, 4),
        100,
        "# swap",
    );
    let colima = Colima::new(&home, "containerd")
        .with_host_os("macos")
        .with_program(&program)
        .with_caller_name("Effigy")
        .with_lima_home(root.path().join("lima"))
        .with_start_home(root.path())
        .with_host_memory_bytes(32 * 1024 * 1024 * 1024)
        .with_managed(spec)
        .unwrap();
    let mode = ColimaAdviceMode::Automated;
    let instance = root.path().join("lima/colima-workspace");
    fs::create_dir_all(&instance).unwrap();
    let error = colima
        .recover_profile("workspace", mode, &mut |_| panic!("must not enter a phase"))
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("Lima instance exists or cannot be inspected"));
    assert!(!home.exists());
    fs::remove_dir(&instance).unwrap();
    let mut phases = Vec::new();
    assert!(colima
        .reset_profile("workspace", mode, &mut |_| {})
        .is_err());
    colima
        .recover_profile("workspace", mode, &mut |phase| phases.push(phase))
        .unwrap();
    assert_eq!(phases.first(), Some(&ColimaRecoveryPhase::Configuring));
    assert_eq!(
        colima.observe_detail("workspace").unwrap(),
        ColimaObservationDetail::Running
    );
    colima.prepare("workspace", None).unwrap();
    fs::write(home.join("low-memory"), "").unwrap();
    let custom = colima.clone().with_caller_name("CustomTool");
    let error = custom
        .ensure_profile_running("workspace", None, mode)
        .unwrap_err();
    assert!(error.to_string().contains("CustomTool did not restart it"));
    fs::remove_file(home.join("low-memory")).unwrap();
    let (_, guard) = colima
        .ensure_profile_running("workspace", None, mode)
        .unwrap();
    drop(guard);
    assert_eq!(
        colima.inspect_ssh_agent_socket("workspace"),
        SshAgentSocketHealth::Healthy
    );
    assert_eq!(
        colima
            .prune_health_check_pidfiles("workspace", root.path(), Duration::from_secs(2))
            .unwrap()
            .deleted(),
        3
    );
    fs::write(home.join("unavailable"), "").unwrap();
    assert!(
        matches!(colima.observe_detail("workspace").unwrap(), ColimaObservationDetail::Unavailable { detail } if detail == "probe  failed")
    );
    fs::remove_file(home.join("unavailable")).unwrap();
    fs::write(home.join("large"), "").unwrap();
    assert!(
        matches!(colima.observe_detail("workspace").unwrap(), ColimaObservationDetail::Unavailable { detail } if detail.len() == 16 * 1024)
    );
    fs::remove_file(home.join("large")).unwrap();
    fs::write(home.join("fail"), "").unwrap();
    assert!(
        matches!(colima.stop_profile("workspace"), Err(ColimaError::CommandFailed { status, stdout, stderr, .. }) if status.code() == Some(9) && stdout == "out put" && stderr == "error detail")
    );
    fs::remove_file(home.join("fail")).unwrap();
    colima.stop_profile("workspace").unwrap();
    colima
        .recover_profile("workspace", mode, &mut |_| {})
        .unwrap();
    #[cfg(not(target_os = "macos"))]
    {
        let instance = root.path().join("lima/colima-workspace");
        fs::create_dir_all(&instance).unwrap();
        fs::write(instance.join("ha.pid"), "12345").unwrap();
        let error = colima
            .reset_profile("workspace", mode, &mut |_| {})
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("host process inspection unavailable"));
        fs::remove_file(instance.join("ha.pid")).unwrap();
    }
    colima
        .reset_profile("workspace", mode, &mut |_| {})
        .unwrap();
    assert_eq!(
        colima.observe_detail("workspace").unwrap(),
        ColimaObservationDetail::Stopped
    );
}

#[test]
fn advice_names_the_caller() {
    let colima = Colima::new("unused", "containerd").with_caller_name("CustomTool");
    let mode = ColimaAdviceMode::Automated;
    assert!(colima
        .profile_force_stop_advice("dev", mode)
        .contains("CustomTool did not run it"));
    assert!(
        colima_profile_force_stop_advice_for("CustomTool", "dev", mode)
            .contains("CustomTool did not run it")
    );
    let decision = || {
        ssh_agent_bring_up_decision_for(
            "CustomTool",
            "dev",
            true,
            || SshAgentSocketHealth::Stale,
            || Ok(SshAgentSymlinkRepair::NoLiveAgent),
            mode,
        )
    };
    assert!(
        matches!(decision(), SshAgentSocketOutcome::Refuse(message) if message.contains("CustomTool did not start"))
    );
    assert!(
        matches!(colima.ssh_agent_bring_up_decision("dev", true, || SshAgentSocketHealth::Stale, || Ok(SshAgentSymlinkRepair::NoLiveAgent), mode), SshAgentSocketOutcome::Refuse(message) if message.contains("CustomTool did not start"))
    );
    assert!(colima_profile_recovery_advice("dev", mode).starts_with("report the degraded profile"));
    assert_eq!(
        Colima::new("unused", "containerd")
            .with_caller_name(" ")
            .caller_name(),
        "Barge"
    );
}

#[test]
fn status_survives_removed_caller_directory() {
    const CHILD: &str = "BARGE_REMOVED_CWD_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = std::path::PathBuf::from(root);
        let cwd = root.join("cwd");
        std::env::set_current_dir(&cwd).unwrap();
        fs::remove_dir(&cwd).unwrap();
        let colima = Colima::new(root.join("home"), "containerd")
            .with_host_os("macos")
            .with_program(root.join("colima"));
        assert_eq!(
            colima.observe_detail("workspace").unwrap(),
            ColimaObservationDetail::Running
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("cwd")).unwrap();
    fs::create_dir(root.path().join("home")).unwrap();
    let program = root.path().join("colima");
    fs::write(&program, "#!/bin/sh\necho 'colima is running'\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "status_survives_removed_caller_directory",
            "--nocapture",
        ])
        .env(CHILD, root.path())
        .status()
        .unwrap();
    assert!(result.success());
}

#[test]
fn colima_failure_reports_the_signal() {
    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("colima");
    fs::write(&program, "#!/bin/sh\nkill -KILL $$\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let colima = Colima::new(root.path(), "containerd")
        .with_host_os("macos")
        .with_program(program)
        .with_managed(ManagedProfile::new(
            "workspace",
            GibRange::new(4, 4),
            GibRange::new(4, 4),
            100,
            "# swap",
        ))
        .unwrap();
    let error = colima.stop_profile("workspace").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("colima stop was killed by SIGKILL (9)"),
        "{error}"
    );
    assert!(
        matches!(error, ColimaError::CommandFailed { status, .. } if std::os::unix::process::ExitStatusExt::signal(&status) == Some(libc::SIGKILL))
    );
}
