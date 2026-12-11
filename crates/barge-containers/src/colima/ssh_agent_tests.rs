use std::cell::Cell;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::ssh_agent::{
    repair_colima_ssh_agent_symlink_with, RepairRaceHooks, RepairRun, NO_RACE_HOOKS,
};
use super::{
    classify_ssh_agent_probe_output, classify_ssh_agent_repair_output,
    compose_service_mounts_host_ssh_agent, ssh_agent_bring_up_decision,
    ssh_agent_socket_probe_script, ColimaAdviceMode, ColimaError, SshAgentSocketHealth,
    SshAgentSocketOutcome, SshAgentSymlinkRepair, FORWARDED_SSH_AGENT_SOCKET,
};

fn socket_fixture_tempdir() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("repair fixture");
    let socket = root.path().join("run/host-services/ssh-auth.sock");
    // Keep below macOS's 104-byte sun_path limit, including room for the
    // terminating NUL and platform-specific sockaddr metadata.
    if socket.as_os_str().as_bytes().len() < 100 {
        return root;
    }

    drop(root);
    tempfile::Builder::new()
        .prefix("barge-ssh-agent-")
        .tempdir_in("/tmp")
        .expect("short socket fixture")
}

#[test]
fn classifies_probe_output() {
    assert_eq!(
        classify_ssh_agent_probe_output("healthy\n"),
        SshAgentSocketHealth::Healthy
    );
    assert_eq!(
        classify_ssh_agent_probe_output("  stale "),
        SshAgentSocketHealth::Stale
    );
    assert_eq!(
        classify_ssh_agent_probe_output("absent\n"),
        SshAgentSocketHealth::Absent
    );
    assert_eq!(
        classify_ssh_agent_probe_output(""),
        SshAgentSocketHealth::Unknown
    );
    assert_eq!(
        classify_ssh_agent_probe_output("garbage"),
        SshAgentSocketHealth::Unknown
    );
}

#[test]
fn mountability_and_broken_partition_the_verdicts() {
    assert!(SshAgentSocketHealth::Healthy.is_mountable());
    assert!(SshAgentSocketHealth::Unknown.is_mountable());
    assert!(!SshAgentSocketHealth::Stale.is_mountable());
    assert!(!SshAgentSocketHealth::Absent.is_mountable());

    assert!(SshAgentSocketHealth::Stale.is_broken());
    assert!(SshAgentSocketHealth::Absent.is_broken());
    assert!(!SshAgentSocketHealth::Healthy.is_broken());
    assert!(!SshAgentSocketHealth::Unknown.is_broken());
}

#[test]
fn probe_script_reports_live_stale_and_absent_sockets() {
    let root = socket_fixture_tempdir();
    // Run the VM probe with its socket path redirected at the fixture;
    // a script that stopped targeting the forwarded socket probes the
    // real (absent) path and fails the healthy case below.
    let run_probe = |source: &Path| {
        let script = ssh_agent_socket_probe_script()
            .replace(FORWARDED_SSH_AGENT_SOCKET, &source.to_string_lossy());
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("probe script runs");
        assert!(output.status.success(), "probe exits zero: {output:?}");
        classify_ssh_agent_probe_output(&String::from_utf8_lossy(&output.stdout))
    };
    // Healthy: the source resolves to a live socket.
    let healthy = root.path().join("agent.sock");
    let _listener = UnixListener::bind(&healthy).expect("live socket");
    assert_eq!(run_probe(&healthy), SshAgentSocketHealth::Healthy);
    // Stale: a dangling symlink where the forwarded socket was.
    let stale = root.path().join("stale.sock");
    std::os::unix::fs::symlink(root.path().join("gone.sock"), &stale).expect("dangling link");
    assert_eq!(run_probe(&stale), SshAgentSocketHealth::Stale);
    // Absent: nothing at the forwarded path.
    assert_eq!(
        run_probe(&root.path().join("missing.sock")),
        SshAgentSocketHealth::Absent
    );
}

/// A fake `colima` that records each invocation and runs only the guest
/// command it is given, so the repair runs against a fixture, not a VM.
fn fake_colima(root: &Path) -> PathBuf {
    let path = root.join("colima");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n[ \"$1\" = ssh ] || exit 1\nshift 4\nexec \"$@\"\n",
        root.join("calls").display()
    );
    std::fs::write(&path, script).expect("fake colima writes");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("fake colima is executable");
    path
}

fn run_repair_with(
    root: &Path,
    colima: &Path,
    forwarded: &Path,
    hooks: RepairRaceHooks<'_>,
) -> Result<SshAgentSymlinkRepair, ColimaError> {
    let forwarded = forwarded.to_string_lossy().into_owned();
    let candidates = root.join("ssh-*/agent.*").to_string_lossy().into_owned();
    repair_colima_ssh_agent_symlink_with(
        "dev",
        Command::new(colima),
        RepairRun {
            forwarded: &forwarded,
            candidates: &candidates,
            privilege: "",
            timeout: Duration::from_secs(20),
            hooks,
        },
    )
}

fn run_repair(root: &Path, colima: &Path, forwarded: &Path) -> SshAgentSymlinkRepair {
    run_repair_with(root, colima, forwarded, NO_RACE_HOOKS).expect("repair command runs")
}

/// A live guest agent under `root/ssh-abc/`, kept alive by the returned listener.
fn live_guest_agent(root: &Path) -> (PathBuf, UnixListener) {
    std::fs::create_dir_all(root.join("ssh-abc")).expect("agent dir");
    let live = root.join("ssh-abc/agent.1");
    let listener = UnixListener::bind(&live).expect("live guest agent");
    (live, listener)
}

/// Whether `path` resolves, through any symlinks, to a socket.
fn is_socket(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
}

#[test]
fn repair_links_an_absent_path_to_a_live_guest_agent_in_place() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    let (live, _agent) = live_guest_agent(root.path());
    let colima = fake_colima(root.path());

    // The missing parent is created and the link points at the live agent.
    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::Repaired {
            source: live.to_string_lossy().into_owned()
        }
    );
    assert!(is_socket(&forwarded));

    // Only the guest `ssh` ran; the fake binary would have failed any other verb.
    let calls = std::fs::read_to_string(root.path().join("calls")).expect("call log");
    assert_eq!(calls.lines().count(), 1);
    assert!(calls
        .lines()
        .all(|line| line.starts_with("ssh --profile dev -- sh -c")));
}

#[test]
fn repair_redirects_a_broken_link_without_touching_the_forwarded_path() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    std::fs::create_dir_all(forwarded.parent().expect("parent")).expect("forwarded dir");
    let missing_target = root.path().join("ssh-old/agent.9");
    std::os::unix::fs::symlink(&missing_target, &forwarded).expect("broken link");
    let (live, _agent) = live_guest_agent(root.path());
    let colima = fake_colima(root.path());

    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::Repaired {
            source: live.to_string_lossy().into_owned()
        }
    );
    // The forwarded path is the same symlink it was; the missing target is
    // now a link to the live agent, so the chain resolves to a socket.
    assert_eq!(
        std::fs::read_link(&forwarded).expect("forwarded link"),
        missing_target
    );
    assert!(is_socket(&forwarded));
    assert!(is_socket(&missing_target));
}

#[test]
fn repair_never_replaces_a_live_socket_or_a_non_socket_entry() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    std::fs::create_dir_all(forwarded.parent().expect("parent")).expect("forwarded dir");
    let (_live, _agent) = live_guest_agent(root.path());
    let colima = fake_colima(root.path());

    // A live socket at the forwarded path is left exactly as it is.
    let live_forwarded = UnixListener::bind(&forwarded).expect("live forwarded socket");
    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::AlreadyLive
    );
    assert!(is_socket(&forwarded));
    drop(live_forwarded);
    std::fs::remove_file(&forwarded).expect("drop forwarded socket");

    // A regular file is never replaced.
    std::fs::write(&forwarded, "not a socket").expect("regular file");
    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::Foreign
    );
    assert!(std::fs::symlink_metadata(&forwarded)
        .expect("forwarded path")
        .file_type()
        .is_file());
    std::fs::remove_file(&forwarded).expect("drop regular file");

    // A symlink to an existing non-socket is not a broken link, so it stays.
    let existing = root.path().join("existing.txt");
    std::fs::write(&existing, "not a socket").expect("existing target");
    std::os::unix::fs::symlink(&existing, &forwarded).expect("symlink to a file");
    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::Foreign
    );
    assert_eq!(
        std::fs::read_link(&forwarded).expect("forwarded link"),
        existing
    );
}

#[test]
fn repair_refuses_cleanly_without_a_live_guest_agent() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    // A stale candidate that is not a socket must never be linked to.
    std::fs::create_dir_all(root.path().join("ssh-old")).expect("stale dir");
    std::fs::write(root.path().join("ssh-old/agent.9"), "not a socket").expect("stale file");
    let colima = fake_colima(root.path());

    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::NoLiveAgent
    );
    assert!(std::fs::symlink_metadata(&forwarded).is_err());
}

/// A broken link with a relative target resolves against the link's own
/// directory. Its missing target is created as a link to the live agent, so
/// the forwarded path recovers without its bytes changing.
#[test]
fn repair_redirects_a_relative_broken_link_to_a_live_guest_agent() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    std::fs::create_dir_all(forwarded.parent().expect("parent")).expect("forwarded dir");
    std::os::unix::fs::symlink("gone.sock", &forwarded).expect("relative broken link");
    let (live, _agent) = live_guest_agent(root.path());
    let colima = fake_colima(root.path());

    assert_eq!(
        run_repair(root.path(), &colima, &forwarded),
        SshAgentSymlinkRepair::Repaired {
            source: live.to_string_lossy().into_owned()
        }
    );
    assert_eq!(
        std::fs::read_link(&forwarded).expect("forwarded link"),
        Path::new("gone.sock"),
        "the forwarded link keeps its own bytes"
    );
    let resolved = forwarded.parent().expect("parent").join("gone.sock");
    assert_eq!(
        std::fs::read_link(&resolved).expect("redirect target"),
        live,
        "the relative target now links to the live agent"
    );
    assert!(is_socket(&forwarded));
}

/// A competing writer fills the resolved relative target before the link.
/// The conditional link fails and the writer's socket survives.
#[test]
fn repair_loses_cleanly_when_a_socket_fills_a_relative_redirect_target_first() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    std::fs::create_dir_all(forwarded.parent().expect("parent")).expect("forwarded dir");
    std::os::unix::fs::symlink("gone.sock", &forwarded).expect("relative broken link");
    let (_live, _agent) = live_guest_agent(root.path());
    let resolved = forwarded.parent().expect("parent").join("gone.sock");
    let racer = root.path().join("racer.sock");
    let _racer = UnixListener::bind(&racer).expect("competing socket");
    let colima = fake_colima(root.path());
    let land_racer = format!("mv '{}' '{}'", racer.display(), resolved.display());

    let outcome = run_repair_with(
        root.path(),
        &colima,
        &forwarded,
        RepairRaceHooks {
            before_link: &land_racer,
        },
    )
    .expect("repair command runs");
    assert_eq!(outcome, SshAgentSymlinkRepair::Failed);
    assert!(is_socket(&resolved), "the competing socket is intact");
}

/// A competing writer fills the absent forwarded path between the repair's
/// check and its link. The link must fail and the writer's socket survive.
#[test]
fn repair_loses_cleanly_when_a_socket_fills_an_absent_path_first() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    let (_live, _agent) = live_guest_agent(root.path());
    let racer = root.path().join("racer.sock");
    let _racer = UnixListener::bind(&racer).expect("competing socket");
    let colima = fake_colima(root.path());
    let land_racer = format!("mv '{}' '{}'", racer.display(), forwarded.display());

    let outcome = run_repair_with(
        root.path(),
        &colima,
        &forwarded,
        RepairRaceHooks {
            before_link: &land_racer,
        },
    )
    .expect("repair command runs");
    assert_eq!(outcome, SshAgentSymlinkRepair::Failed);
    assert!(is_socket(&forwarded), "the competing socket is intact");
}

/// A competing writer fills the missing link target between the check and
/// the link. The conditional link fails, and the writer's socket survives.
#[test]
fn repair_loses_cleanly_when_a_socket_fills_the_redirect_target_first() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    std::fs::create_dir_all(forwarded.parent().expect("parent")).expect("forwarded dir");
    let missing_target = root.path().join("ssh-old/agent.9");
    std::os::unix::fs::symlink(&missing_target, &forwarded).expect("broken link");
    let (_live, _agent) = live_guest_agent(root.path());
    std::fs::create_dir_all(missing_target.parent().expect("target dir")).expect("target dir");
    let racer = root.path().join("racer.sock");
    let _racer = UnixListener::bind(&racer).expect("competing socket");
    let colima = fake_colima(root.path());
    let land_racer = format!("mv '{}' '{}'", racer.display(), missing_target.display());

    let outcome = run_repair_with(
        root.path(),
        &colima,
        &forwarded,
        RepairRaceHooks {
            before_link: &land_racer,
        },
    )
    .expect("repair command runs");
    assert_eq!(outcome, SshAgentSymlinkRepair::Failed);
    assert!(is_socket(&missing_target), "the competing socket is intact");
    assert_eq!(
        std::fs::read_link(&forwarded).expect("forwarded link"),
        missing_target,
        "the forwarded link is unchanged"
    );
}

/// A competing writer replaces the forwarded broken link with its own live
/// socket between the check and the link. The repair must not displace that
/// socket: the forwarded path keeps it, and the repair never reports the
/// writer's socket as its own change.
#[test]
fn repair_never_displaces_a_socket_that_replaces_the_broken_link_mid_repair() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    std::fs::create_dir_all(forwarded.parent().expect("parent")).expect("forwarded dir");
    let missing_target = root.path().join("ssh-old/agent.9");
    std::os::unix::fs::symlink(&missing_target, &forwarded).expect("broken link");
    let (_live, _agent) = live_guest_agent(root.path());
    let racer = root.path().join("racer.sock");
    let _racer = UnixListener::bind(&racer).expect("competing socket");
    let colima = fake_colima(root.path());
    let swap_racer = format!("mv -f '{}' '{}'", racer.display(), forwarded.display());

    let outcome = run_repair_with(
        root.path(),
        &colima,
        &forwarded,
        RepairRaceHooks {
            before_link: &swap_racer,
        },
    )
    .expect("repair command runs");
    assert!(
        !matches!(outcome, SshAgentSymlinkRepair::Failed),
        "the path resolves to the competing socket: {outcome:?}"
    );
    assert!(is_socket(&forwarded), "the competing socket is intact");
}

#[test]
fn repair_is_bounded_by_its_timeout() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    // A `colima` that never returns: the repair must give up at its deadline.
    let colima = root.path().join("colima-slow");
    std::fs::write(&colima, "#!/bin/sh\nexec sleep 5\n").expect("slow colima");
    std::fs::set_permissions(&colima, std::fs::Permissions::from_mode(0o755))
        .expect("slow colima is executable");
    let forwarded_text = forwarded.to_string_lossy().into_owned();
    let candidates = root
        .path()
        .join("ssh-*/agent.*")
        .to_string_lossy()
        .into_owned();
    let started = Instant::now();
    let result = repair_colima_ssh_agent_symlink_with(
        "dev",
        Command::new(&colima),
        RepairRun {
            forwarded: &forwarded_text,
            candidates: &candidates,
            privilege: "",
            timeout: Duration::from_millis(300),
            hooks: NO_RACE_HOOKS,
        },
    );
    assert!(result.is_err(), "a hung repair must fail: {result:?}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the repair returned at its deadline, not after the sleep: {:?}",
        started.elapsed()
    );
}

#[test]
fn classifies_repair_output() {
    assert_eq!(
        classify_ssh_agent_repair_output("repaired /tmp/ssh-x/agent.1\n"),
        SshAgentSymlinkRepair::Repaired {
            source: "/tmp/ssh-x/agent.1".to_owned()
        }
    );
    assert_eq!(
        classify_ssh_agent_repair_output("live\n"),
        SshAgentSymlinkRepair::AlreadyLive
    );
    assert_eq!(
        classify_ssh_agent_repair_output("foreign"),
        SshAgentSymlinkRepair::Foreign
    );
    assert_eq!(
        classify_ssh_agent_repair_output("no-live-agent"),
        SshAgentSymlinkRepair::NoLiveAgent
    );
    assert_eq!(
        classify_ssh_agent_repair_output("failed"),
        SshAgentSymlinkRepair::Failed
    );
    assert_eq!(
        classify_ssh_agent_repair_output(""),
        SshAgentSymlinkRepair::Failed
    );
    assert_eq!(
        classify_ssh_agent_repair_output("garbage"),
        SshAgentSymlinkRepair::Failed
    );
}

#[test]
fn compose_mount_detection_follows_the_primary_service_only() {
    let mounted = "services:\n  workspace:\n    volumes:\n      - /run/host-services/ssh-auth.sock:/run/host-services/ssh-auth.sock\n";
    assert_eq!(
        compose_service_mounts_host_ssh_agent(mounted, "workspace"),
        Some(true)
    );
    let long_form = "services:\n  workspace:\n    volumes:\n      - type: bind\n        source: /x\n        target: /run/host-services/ssh-auth.sock\n";
    assert_eq!(
        compose_service_mounts_host_ssh_agent(long_form, "workspace"),
        Some(true)
    );
    // An opted-out workspace, and a sidecar that mounts the socket, both do not mount it.
    let opted_out = "services:\n  workspace:\n    volumes:\n      - /x:/y\n";
    assert_eq!(
        compose_service_mounts_host_ssh_agent(opted_out, "workspace"),
        Some(false)
    );
    let sidecar_only = "services:\n  workspace:\n    image: x\n  tools:\n    volumes:\n      - /run/host-services/ssh-auth.sock:/run/host-services/ssh-auth.sock\n";
    assert_eq!(
        compose_service_mounts_host_ssh_agent(sidecar_only, "workspace"),
        Some(false)
    );
    assert_eq!(
        compose_service_mounts_host_ssh_agent(mounted, "absent"),
        None
    );
}

#[test]
fn opted_out_workload_never_probes_or_repairs_the_shared_vm() {
    let outcome = ssh_agent_bring_up_decision(
        "dev",
        false,
        || panic!("an opted-out workload must not probe the VM socket"),
        || panic!("an opted-out workload must not repair the VM socket"),
        ColimaAdviceMode::Automated,
    );
    assert_eq!(outcome, SshAgentSocketOutcome::Proceed { relinked: None });
}

#[test]
fn healthy_mounting_workload_proceeds_without_a_repair() {
    let outcome = ssh_agent_bring_up_decision(
        "dev",
        true,
        || SshAgentSocketHealth::Healthy,
        || panic!("a healthy socket must not be repaired"),
        ColimaAdviceMode::Automated,
    );
    assert_eq!(outcome, SshAgentSocketOutcome::Proceed { relinked: None });
}

#[test]
fn mounting_workload_with_a_repairable_socket_proceeds_with_the_relink() {
    let outcome = ssh_agent_bring_up_decision(
        "dev",
        true,
        || SshAgentSocketHealth::Stale,
        || {
            Ok(SshAgentSymlinkRepair::Repaired {
                source: "/tmp/ssh-x/agent.1".to_owned(),
            })
        },
        ColimaAdviceMode::Automated,
    );
    assert_eq!(
        outcome,
        SshAgentSocketOutcome::Proceed {
            relinked: Some("/tmp/ssh-x/agent.1".to_owned())
        }
    );
}

#[test]
fn mounting_workload_refuses_when_the_socket_is_absent_and_no_agent_exists() {
    let repairs = Cell::new(0);
    let outcome = ssh_agent_bring_up_decision(
        "dev",
        true,
        || SshAgentSocketHealth::Absent,
        || {
            repairs.set(repairs.get() + 1);
            Ok(SshAgentSymlinkRepair::NoLiveAgent)
        },
        ColimaAdviceMode::Interactive,
    );
    assert_eq!(repairs.get(), 1);
    let SshAgentSocketOutcome::Refuse(message) = outcome else {
        panic!("an absent socket the workspace mounts refuses");
    };
    assert!(
        message.contains("Barge did not start the workspace"),
        "{message}"
    );
    assert!(message.contains("colima restart dev"), "{message}");
}

#[test]
fn mounting_workload_refusal_for_non_interactive_callers_never_suggests_stop_or_restart() {
    for health in [SshAgentSocketHealth::Stale, SshAgentSocketHealth::Absent] {
        let outcome = ssh_agent_bring_up_decision(
            "dev",
            true,
            || health,
            || Ok(SshAgentSymlinkRepair::NoLiveAgent),
            ColimaAdviceMode::Automated,
        );
        let SshAgentSocketOutcome::Refuse(message) = outcome else {
            panic!("a mounting workload refuses without a live agent: {health:?}");
        };
        assert!(
            message.contains("report the degraded profile to the host operator"),
            "{message}"
        );
        assert!(!message.contains("colima restart"), "{message}");
        assert!(!message.contains("colima stop"), "{message}");
    }
}

#[test]
fn mounting_workload_refuses_when_the_repair_cannot_run() {
    let outcome = ssh_agent_bring_up_decision(
        "dev",
        true,
        || SshAgentSocketHealth::Stale,
        || {
            Err(ColimaError::CommandFailed {
                operation: "colima SSH-agent symlink repair",
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: String::new(),
                stderr: String::new(),
            })
        },
        ColimaAdviceMode::Automated,
    );
    assert!(matches!(outcome, SshAgentSocketOutcome::Refuse(_)));
}

#[test]
fn repair_failure_never_exposes_secret_bearing_stderr() {
    let root = socket_fixture_tempdir();
    let forwarded = root.path().join("run/host-services/ssh-auth.sock");
    let colima = root.path().join("colima-secret-fail");
    std::fs::write(
        &colima,
        "#!/bin/sh\nprintf 'SSH_PRIVATE_KEY=secret-repair-leak-777\\n' >&2\nexit 23\n",
    )
    .expect("secret-failing colima");
    std::fs::set_permissions(&colima, std::fs::Permissions::from_mode(0o755))
        .expect("chmod secret-failing colima");
    let forwarded_text = forwarded.to_string_lossy().into_owned();
    let candidates = root
        .path()
        .join("ssh-*/agent.*")
        .to_string_lossy()
        .into_owned();
    let error = repair_colima_ssh_agent_symlink_with(
        "dev",
        Command::new(&colima),
        RepairRun {
            forwarded: &forwarded_text,
            candidates: &candidates,
            privilege: "",
            timeout: Duration::from_secs(5),
            hooks: NO_RACE_HOOKS,
        },
    )
    .expect_err("failing colima ssh must return Err");
    assert!(matches!(
        error,
        ColimaError::CommandFailed { status, .. } if status.code() == Some(23)
    ));
    let error = error.to_string();
    assert!(
        !error.contains("secret-repair-leak-777") && !error.contains("SSH_PRIVATE_KEY"),
        "repair diagnostics must never leak raw stderr: {error}"
    );
}

#[test]
fn non_macos_ssh_agent_operations_do_not_invoke_colima() {
    let root = socket_fixture_tempdir();
    let calls = root.path().join("calls");
    let colima_bin = fake_colima(root.path());
    let colima = super::Colima::new(root.path(), "containerd").with_program(&colima_bin);

    assert_eq!(
        colima.inspect_ssh_agent_socket_for_os("linux", "dev", None),
        SshAgentSocketHealth::Unknown
    );
    let repair_err = colima
        .repair_ssh_agent_symlink_for_os("linux", "dev")
        .expect_err("repair must refuse outside macOS");
    assert!(
        matches!(repair_err, ColimaError::UnsupportedPlatform { .. }),
        "{repair_err}"
    );
    assert!(
        !calls.exists(),
        "non-macOS SSH-agent operations must never invoke colima"
    );
}
