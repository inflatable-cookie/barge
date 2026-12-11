use std::cell::RefCell;
use std::fs;
#[cfg(target_os = "macos")]
use std::fs::OpenOptions;
#[cfg(target_os = "macos")]
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use super::runtime::COLIMA_START_TIMEOUT;
use super::runtime::{
    ensure_running_profile_runtime_ready, is_degraded_ssh_auth_start_failure,
    recover_degraded_ssh_auth_start, require_macos_host, run_capture, wait_for_runtime_readiness,
    CapturedCommandFailure,
};
#[cfg(target_os = "macos")]
use super::ColimaEnsureReport;
use super::{
    colima_buildkit_probe_args, colima_profile_force_stop_advice, colima_profile_lock_path,
    colima_profile_recovery_advice, colima_runtime_probe_args, colima_stop_command,
    nerdctl_profile_names_for_all_states, parse_colima_profiles, running_nerdctl_profile_names,
    CallerContext, Colima, ColimaAdviceMode, ColimaError, GibRange, ManagedProfile,
    SshAgentSymlinkRepair, COLIMA_UNIT_START_TIMEOUT,
};

const GIB: u64 = 1024 * 1024 * 1024;

/// A development profile: memory a quarter of host RAM within 4..=32 GiB, swap
/// within 4..=16 GiB, and a 300 GiB disk for a new profile.
fn dev_profile() -> ManagedProfile {
    ManagedProfile {
        name: "dev".to_owned(),
        cpu: None,
        memory_gib: GibRange::new(4, 32),
        swap_gib: GibRange::new(4, 16),
        default_disk_gib: 300,
        configured_disk_gib: None,
        swap_marker: "# managed-swap".to_owned(),
        mounts: None,
    }
}

/// A release/build profile: 4 vCPUs and 8 GiB RAM whatever the host, and a
/// 100 GiB disk for a new profile.
fn release_profile() -> ManagedProfile {
    ManagedProfile {
        name: "release".to_owned(),
        cpu: Some(4),
        memory_gib: GibRange::new(8, 8),
        swap_gib: GibRange::new(8, 8),
        default_disk_gib: 100,
        configured_disk_gib: None,
        swap_marker: "# managed-swap".to_owned(),
        mounts: None,
    }
}

/// Fake `colima` for the managed-profile lifecycle tests: `listed` is the
/// profile's presence in `colima list`, `running` its VM state, and every
/// invocation is recorded in order.
const MANAGED_PROFILE_FAKE_COLIMA: &str = r#"#!/bin/sh
set -eu
root="__FIXTURE__"
printf '%s\n' "$*" >> "$root/colima-calls"
case "$1" in
  status)
    if [ -f "$root/runtime-empty" ]; then
      printf 'error retrieving current runtime: empty value\n' >&2
      exit 1
    elif [ -f "$root/broken" ]; then
      printf 'Colima profile is broken\n' >&2
      exit 1
    elif [ -f "$root/status-unknown" ]; then
      printf 'status unavailable\n' >&2
      exit 1
    elif [ -f "$root/running" ]; then
      printf 'INFO[0000] colima is running\n'
    else
      printf 'time="now" level=fatal msg="colima [profile=dev] is not running"\n'
      exit 1
    fi
    ;;
  list)
    if [ -f "$root/list-fails" ]; then
      printf 'SECRET_TOKEN=list-secret-999\n' >&2
      exit 1
    fi
    if [ -f "$root/listed" ]; then
      if [ -f "$root/list-status" ]; then state=$(cat "$root/list-status")
      elif [ -f "$root/running" ]; then state=Running
      else state=Stopped; fi
      if [ -f "$root/under-floor" ]; then memory=2147483648; disk=1073741824
      elif [ -f "$root/small" ]; then memory=8589934592; disk=1073741824
      else memory=34359738368; disk=322122547200; fi
      if [ -f "$root/release-profile" ]; then profile=release
      elif [ -f "$root/custom-profile" ]; then profile=custom
      else profile=dev; fi
      printf '{"name":"%s","status":"%s","cpus":2,"memory":%s,"disk":%s}\n' "$profile" "$state" "$memory" "$disk"
    fi
    ;;
  start)
    printf '%s\n' "$PWD" "${TMPDIR-unset}" "${TMP-unset}" "${TEMP-unset}" "$COLIMA_HOME" "${LIMA_HOME-unset}" > "$root/start-env"
    if [ -f "$root/secret-start-fail" ]; then
      printf 'SECRET_TOKEN=stdout-secret-12345\n'
      printf 'SECRET_TOKEN=stderr-secret-67890\n' >&2
      exit 7
    fi
    if [ -f "$root/start-timeout" ]; then
      : > "$root/start-entered"
      printf '%s\n' "$$" > "$root/start-pid"
      if [ -f "$root/start-timeout-running" ]; then
        : > "$root/running"; : > "$root/listed"
      elif [ -f "$root/start-timeout-broken" ]; then
        : > "$root/broken"
      elif [ -f "$root/start-timeout-unknown" ]; then
        : > "$root/status-unknown"
      fi
      sleep 30
      : > "$root/start-finished"
      exit 0
    fi
    # Simulate Colima 0.10.3's default `--save-config=true` pre-run hook:
    # unless `--save-config=false` is passed, starting a profile saves merged
    # config back to `$COLIMA_HOME/<profile>/colima.yaml`.
    if ! printf '%s\n' "$*" | grep -q -- '--save-config=false'; then
      start_profile=""
      prev=""
      for arg in "$@"; do
        if [ "$prev" = "--profile" ]; then start_profile="$arg"; break; fi
        prev="$arg"
      done
      if [ -n "$start_profile" ] && [ -f "$COLIMA_HOME/$start_profile/colima.yaml" ]; then
        printf '# saved-by-colima-default\n' >> "$COLIMA_HOME/$start_profile/colima.yaml"
      fi
    fi
    if [ -f "$root/degraded-start" ]; then
      rm -f "$root/degraded-start"
      : > "$root/running"; : > "$root/listed"; : > "$root/units-stopped"
      printf '%s\n' '[fatal] error starting vm: VM is DEGRADED' 'ln: /run/host-services/ssh-auth.sock: No such file or directory' 'SECRET_TOKEN=degraded-secret-42' >&2
      exit 1
    fi
    if [ -f "$root/empty-runtime-after-first-start" ]; then
      rm -f "$root/empty-runtime-after-first-start"
      : > "$root/runtime-empty"
    elif [ -f "$root/clear-empty-runtime-at-start" ]; then
      rm -f "$root/runtime-empty"
    fi
    : > "$root/running"; : > "$root/listed"; printf 'started\n' ;;
  stop)
    if [ -f "$root/pause-on-stop" ]; then
      : > "$root/stop-entered"
      while [ ! -f "$root/release-stop" ]; do
        sleep 0.02
      done
    fi
    if [ ! -f "$root/stop-stays-running" ]; then rm -f "$root/running"; fi; printf 'stopped\n' ;;
  nerdctl)
    if [ -f "$root/units-stopped" ] && printf '%s\n' "$*" | grep -q -- ' info$'; then
      printf 'containerd is not running\n' >&2
      exit 1
    fi
    if printf '%s\n' "$*" | grep -q -- '-- ps -q'; then
      if [ -f "$root/ps-fails" ]; then
        printf 'containerd unavailable\n' >&2
        exit 1
      fi
      if [ -f "$root/ps-running" ]; then
        printf 'abc123def456\n'
      fi
    fi
    exit 0
    ;;
  ssh)
    case "$*" in
      *ssh-auth.sock*)
        if [ -f "$root/no-live-agent" ]; then printf 'no-live-agent\n'; exit 0; fi
        printf 'repaired /tmp/ssh-fixture/agent.1\n'; exit 0 ;;
      *systemctl*start*containerd*)
        rm -f "$root/units-stopped"; printf 'units started\n'; exit 0 ;;
      *buildctl*)
        if [ -f "$root/units-stopped" ]; then printf 'buildkitd unavailable\n' >&2; exit 1; fi
        exit 0 ;;
      *) exit 0 ;;
    esac ;;
  *) printf 'unexpected colima invocation: %s\n' "$*" >&2; exit 1 ;;
esac
"#;

struct ManagedProfileFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    colima_home: PathBuf,
    lock_dir: PathBuf,
    fake_colima: PathBuf,
}

impl ManagedProfileFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical fixture");
        let bin = root.join("bin");
        let home = root.join("home");
        let colima_home = home.join(".colima");
        let lock_dir = colima_home.join(".effigy-profile-locks");
        fs::create_dir_all(&bin).expect("mkdir bin");
        fs::create_dir_all(&colima_home).expect("mkdir Colima home");
        let fake_colima = bin.join("colima");
        fs::write(
            &fake_colima,
            MANAGED_PROFILE_FAKE_COLIMA.replace("__FIXTURE__", &root.to_string_lossy()),
        )
        .expect("write fake colima");
        let mut permissions = fs::metadata(&fake_colima).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_colima, permissions).expect("chmod fake colima");
        Self {
            _dir: dir,
            root,
            home,
            colima_home,
            lock_dir,
            fake_colima,
        }
    }

    fn base_colima(&self) -> Colima {
        Colima::new(&self.colima_home, "containerd")
            .with_program(&self.fake_colima)
            .with_lock_dir(&self.lock_dir)
            .with_start_home(&self.home)
            .with_dns(["1.1.1.1", "8.8.8.8"])
            .with_host_memory_bytes(128 * GIB)
    }

    fn colima(&self) -> Colima {
        self.base_colima()
            .with_managed(dev_profile())
            .and_then(|c| c.with_managed(release_profile()))
            .expect("managed profiles")
    }

    #[cfg(target_os = "macos")]
    fn state(&self, name: &str) {
        fs::write(self.root.join(name), "").expect("fixture state");
    }

    #[cfg(target_os = "macos")]
    fn has_state(&self, name: &str) -> bool {
        self.root.join(name).is_file()
    }

    #[cfg(target_os = "macos")]
    fn write_colima_config(&self, body: &str) {
        self.write_colima_profile_config("dev", body);
    }

    #[cfg(target_os = "macos")]
    fn write_colima_profile_config(&self, name: &str, body: &str) {
        let profile = self.colima_home.join(name);
        fs::create_dir_all(&profile).expect("mkdir profile");
        fs::write(profile.join("colima.yaml"), body).expect("write colima config");
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.root.join("colima-calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn clear_calls(&self) {
        let _ = fs::remove_file(self.root.join("colima-calls"));
    }
}

#[test]
fn colima_runtime_graceful_stop_never_delegates_force() {
    let stop = colima_stop_command("dev");
    assert_eq!(stop.args, ["stop", "--profile", "dev"]);
}

#[test]
fn lock_path_matches_plain_and_sanitized_fnv1a64_naming() {
    let dir = Path::new("/tmp/locks");
    assert_eq!(
        colima_profile_lock_path(dir, "dev"),
        PathBuf::from("/tmp/locks/dev.lock")
    );
    assert_eq!(
        colima_profile_lock_path(dir, "my-profile_1"),
        PathBuf::from("/tmp/locks/my-profile_1.lock")
    );
    // Names starting with '.' or containing non-plain chars use <sanitized>-<fnv1a64>.lock.
    let dot_lock = colima_profile_lock_path(dir, ".hidden");
    let dot_name = dot_lock.file_name().unwrap().to_str().unwrap();
    assert!(dot_name.starts_with("_hidden-"), "{dot_name}");
    assert!(dot_name.ends_with(".lock"), "{dot_name}");
    // 16 hex digits for the FNV-1a 64-bit hash.
    let hex = dot_name
        .strip_prefix("_hidden-")
        .unwrap()
        .strip_suffix(".lock")
        .unwrap();
    assert_eq!(hex.len(), 16, "{dot_name}");
    assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()), "{dot_name}");

    // Empty name falls back to "profile" stem.
    let empty_lock = colima_profile_lock_path(dir, "");
    let empty_name = empty_lock.file_name().unwrap().to_str().unwrap();
    assert_eq!(empty_name, "profile-cbf29ce484222325.lock");
}

#[test]
fn parse_colima_profiles_reads_disk_bytes() {
    let entries = parse_colima_profiles(
        r#"{"name":"dev","status":"Running","cpus":2,"memory":34359738368,"disk":322122547200}"#,
    )
    .expect("parse profiles");

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "dev");
    assert_eq!(entries[0].runtime, "");
    assert_eq!(entries[0].disk, 300 * GIB);
}

#[test]
fn colima_profile_discovery_skips_explicit_non_containerd_runtimes() {
    let entries = parse_colima_profiles(concat!(
        r#"{"name":"containerd","status":"Running","runtime":"containerd","cpus":2,"memory":1,"disk":1}"#,
        "\n",
        r#"{"name":"docker","status":"Running","runtime":"docker","cpus":2,"memory":1,"disk":1}"#,
        "\n",
        r#"{"name":"legacy","status":"Running","cpus":2,"memory":1,"disk":1}"#,
        "\n",
        r#"{"name":"stopped-docker","status":"Stopped","runtime":"docker","cpus":2,"memory":1,"disk":1}"#,
        "\n",
        r#"{"name":"stopped-legacy","status":"Stopped","runtime":"","cpus":2,"memory":1,"disk":1}"#
    ))
    .expect("parse profiles");

    assert_eq!(entries[0].runtime, "containerd");
    assert_eq!(entries[1].runtime, "docker");
    assert_eq!(entries[2].runtime, "");
    assert_eq!(
        running_nerdctl_profile_names(&entries),
        ["containerd", "legacy"]
    );
    assert_eq!(
        nerdctl_profile_names_for_all_states(&entries),
        (
            vec!["containerd".to_owned(), "legacy".to_owned()],
            vec!["stopped-legacy".to_owned()]
        )
    );
}

fn degraded_failure(stderr: &str) -> CapturedCommandFailure {
    CapturedCommandFailure {
        operation: "colima start",
        status: std::process::ExitStatus::from_raw(1 << 8),
        stdout: String::new(),
        stderr: stderr.to_owned(),
    }
}

#[test]
fn degraded_start_detection_needs_the_degraded_exit_and_the_agent_socket() {
    assert!(is_degraded_ssh_auth_start_failure(&degraded_failure(
        "[fatal] error starting vm: VM is DEGRADED\nln: /run/host-services/ssh-auth.sock: No such file or directory"
    )));
    assert!(!is_degraded_ssh_auth_start_failure(&degraded_failure(
        "containerd failed to start"
    )));
    assert!(!is_degraded_ssh_auth_start_failure(&degraded_failure(
        "VM is DEGRADED: buildkit failed"
    )));
}

#[test]
fn degraded_start_recovers_by_repairing_the_socket_then_starting_units() {
    let calls = RefCell::new(Vec::new());
    let result = recover_degraded_ssh_auth_start(
        "CustomTool",
        "dev",
        ColimaAdviceMode::Automated,
        || {
            calls.borrow_mut().push("repair");
            Ok(SshAgentSymlinkRepair::Repaired {
                source: "/tmp/ssh-x/agent.1".to_owned(),
            })
        },
        |_| {
            calls.borrow_mut().push("wait");
            Ok(())
        },
        || {
            calls.borrow_mut().push("start_units");
            Ok(())
        },
    );
    assert!(result.is_ok(), "recovery succeeds: {result:?}");
    assert_eq!(calls.into_inner(), ["repair", "start_units", "wait"]);
}

#[test]
fn degraded_start_without_a_live_guest_agent_refuses_without_unit_start() {
    let calls = RefCell::new(Vec::new());
    let result = recover_degraded_ssh_auth_start(
        "CustomTool",
        "dev",
        ColimaAdviceMode::Automated,
        || {
            calls.borrow_mut().push("repair");
            Ok(SshAgentSymlinkRepair::NoLiveAgent)
        },
        |_| {
            calls.borrow_mut().push("wait");
            Ok(())
        },
        || {
            calls.borrow_mut().push("start_units");
            Ok(())
        },
    );
    let Err(ColimaError::Refused { message, .. }) = result else {
        panic!("expected a refusal");
    };
    assert_eq!(calls.into_inner(), ["repair"]);
    assert!(message.contains("no live forwarded SSH-agent socket"));
    assert!(message.contains("CustomTool did not stop or restart"));
    assert!(message.contains("report the degraded profile to the host operator"));
    assert!(!message.contains("colima stop"));
    assert!(!message.contains("colima restart"));
}

#[test]
fn degraded_start_refuses_when_runtime_units_do_not_recover() {
    let result = recover_degraded_ssh_auth_start(
        "CustomTool",
        "dev",
        ColimaAdviceMode::Automated,
        || {
            Ok(SshAgentSymlinkRepair::Repaired {
                source: "/tmp/ssh-x/agent.1".to_owned(),
            })
        },
        |_| Err("nerdctl info: containerd not ready".to_owned()),
        || Ok(()),
    );
    let Err(ColimaError::Refused { message, .. }) = result else {
        panic!("expected a refusal");
    };
    assert!(message.contains("runtime probe: nerdctl info: containerd not ready"));
    assert!(message.contains("did not recover in place"));
}

#[test]
fn degraded_start_refuses_when_the_repair_command_cannot_run() {
    let calls = RefCell::new(Vec::new());
    let result = recover_degraded_ssh_auth_start(
        "CustomTool",
        "dev",
        ColimaAdviceMode::Interactive,
        || {
            calls.borrow_mut().push("repair");
            Err(ColimaError::CommandFailed {
                operation: "colima SSH-agent symlink repair",
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: String::new(),
                stderr: String::new(),
            })
        },
        |_| Ok(()),
        || {
            calls.borrow_mut().push("start_units");
            Ok(())
        },
    );
    let Err(ColimaError::Refused { message, .. }) = result else {
        panic!("expected a refusal");
    };
    assert_eq!(calls.into_inner(), ["repair"]);
    assert!(message.contains("symlink repair: colima SSH-agent symlink repair failed"));
}

#[test]
fn degraded_start_with_an_already_live_socket_continues_to_units() {
    let calls = RefCell::new(Vec::new());
    let result = recover_degraded_ssh_auth_start(
        "CustomTool",
        "dev",
        ColimaAdviceMode::Automated,
        || {
            calls.borrow_mut().push("repair");
            Ok(SshAgentSymlinkRepair::AlreadyLive)
        },
        |_| {
            calls.borrow_mut().push("wait");
            Ok(())
        },
        || {
            calls.borrow_mut().push("start_units");
            Ok(())
        },
    );
    assert!(
        result.is_ok(),
        "a live socket still starts the units: {result:?}"
    );
    assert_eq!(calls.into_inner(), ["repair", "start_units", "wait"]);
}

#[test]
fn degraded_start_refuses_a_foreign_path_without_unit_start() {
    let calls = RefCell::new(Vec::new());
    let result = recover_degraded_ssh_auth_start(
        "CustomTool",
        "dev",
        ColimaAdviceMode::Automated,
        || {
            calls.borrow_mut().push("repair");
            Ok(SshAgentSymlinkRepair::Foreign)
        },
        |_| Ok(()),
        || {
            calls.borrow_mut().push("start_units");
            Ok(())
        },
    );
    let Err(ColimaError::Refused { message, .. }) = result else {
        panic!("expected a refusal");
    };
    assert_eq!(calls.into_inner(), ["repair"]);
    assert!(message.contains("never replaces"), "{message}");
}

#[test]
fn runtime_readiness_waits_through_delayed_containerd_and_buildkit_startup() {
    let mut attempts = 0;
    wait_for_runtime_readiness(
        Duration::from_secs(1),
        Duration::from_millis(1),
        |_| {
            attempts += 1;
            match attempts {
                1 => Err("nerdctl info cannot reach containerd yet".to_owned()),
                2 => Err("buildctl workers cannot reach BuildKit yet".to_owned()),
                _ => Ok(()),
            }
        },
        |_| {},
    )
    .expect("runtime should become ready");
    assert_eq!(attempts, 3);
}

#[test]
fn runtime_readiness_permanent_failure_is_bounded_and_keeps_last_diagnostic() {
    let started = Instant::now();
    let error = wait_for_runtime_readiness(
        Duration::from_millis(10),
        Duration::from_millis(1),
        |_| Err("containerd endpoint unavailable".to_owned()),
        |_| {},
    )
    .expect_err("permanent runtime failure should time out");

    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        error,
        "Colima containerd and BuildKit did not become ready within 10ms; last runtime probe: containerd endpoint unavailable"
    );
}

#[test]
fn runtime_readiness_subsecond_final_probe_never_reports_zero_seconds_and_names_window() {
    let mut probe_calls = 0;
    let window_error = wait_for_runtime_readiness(
        Duration::from_millis(1200),
        Duration::from_millis(1),
        |remaining| {
            probe_calls += 1;
            if probe_calls == 1 {
                std::thread::sleep(Duration::from_millis(850));
                Err("nerdctl info: containerd not ready yet".to_owned())
            } else {
                assert!(
                    remaining < Duration::from_secs(1),
                    "remaining={remaining:?}"
                );
                let per_probe = (remaining / 2).max(Duration::from_millis(1));
                let mut command = Command::new("/bin/sh");
                command.args(["-c", "/bin/sleep 2"]);
                let failure = run_capture(command, "Colima containerd readiness probe", per_probe)
                    .expect_err("sub-second final probe should time out");
                Err(failure.to_string())
            }
        },
        std::thread::sleep,
    )
    .expect_err("readiness window should time out");

    assert!(
        window_error.contains("within 1s"),
        "names readiness window: {window_error}"
    );
    assert!(
        !window_error.contains("after 0s"),
        "never truncates sub-second probe to 0s: {window_error}"
    );
    assert!(
        !window_error.contains("\nstdout:\n"),
        "omits empty stdout block: {window_error}"
    );
    assert!(
        window_error.contains("ms: owned capture child terminated and reaped"),
        "reports sub-second timeout honestly in milliseconds: {window_error}"
    );
}

#[test]
fn warm_colima_profile_is_reused_without_starting_units() {
    let mut wait_timeouts = Vec::new();
    let started = ensure_running_profile_runtime_ready(
        "CustomTool",
        "dev",
        Duration::from_secs(30),
        ColimaAdviceMode::Automated,
        |timeout| {
            wait_timeouts.push(timeout);
            Ok(())
        },
        || panic!("a ready profile never starts units"),
    )
    .expect("warm profile should be reusable");

    assert!(!started);
    assert_eq!(wait_timeouts, vec![Duration::from_secs(30)]);
}

#[test]
fn stopped_runtime_units_are_started_without_restarting_the_vm() {
    let mut attempts = 0;
    let mut unit_starts = 0;
    let started = ensure_running_profile_runtime_ready(
        "CustomTool",
        "dev",
        Duration::from_secs(30),
        ColimaAdviceMode::Automated,
        |timeout| {
            attempts += 1;
            if attempts == 1 {
                Err("containerd socket missing".to_owned())
            } else {
                assert_eq!(timeout, COLIMA_UNIT_START_TIMEOUT);
                Ok(())
            }
        },
        || {
            unit_starts += 1;
            Ok(())
        },
    )
    .expect("unit start recovers the runtime");

    assert!(started);
    assert_eq!(unit_starts, 1);
    assert_eq!(attempts, 2);
}

#[test]
fn runtime_that_survives_the_bounded_unit_start_is_refused_not_restarted() {
    let mut attempts = 0;
    let mut unit_starts = 0;
    let error = ensure_running_profile_runtime_ready(
        "CustomTool",
        "dev",
        Duration::from_secs(30),
        ColimaAdviceMode::Automated,
        |_| {
            attempts += 1;
            Err("nerdctl info cannot reach containerd".to_owned())
        },
        || {
            unit_starts += 1;
            Ok(())
        },
    )
    .expect_err("a runtime that stays unavailable is refused");

    assert_eq!(unit_starts, 1, "the bounded unit start runs exactly once");
    assert_eq!(attempts, 2, "both runtime probes are bounded observations");
    let rendered = error.to_string();
    assert!(rendered.contains("`dev`"), "names the profile: {rendered}");
    assert!(
        rendered.contains("CustomTool did not stop or restart the profile"),
        "the refusal states what it did not do: {rendered}"
    );
    assert!(rendered.contains("report the degraded profile to the host operator"));
    assert!(!rendered.contains("colima stop"));
    assert!(
        rendered.contains("nerdctl info cannot reach containerd"),
        "keeps the last runtime diagnostic: {rendered}"
    );
}

#[test]
fn failed_unit_start_is_refused_without_a_vm_restart() {
    let error = ensure_running_profile_runtime_ready(
        "CustomTool",
        "dev",
        Duration::from_secs(30),
        ColimaAdviceMode::Automated,
        |_| Err("buildctl cannot reach BuildKit".to_owned()),
        || Err("systemctl start containerd buildkit timed out".to_owned()),
    )
    .expect_err("a refused unit start does not fall back to a VM restart");

    let rendered = error.to_string();
    assert!(
        rendered.contains("systemctl start containerd buildkit timed out"),
        "names the unit-start failure: {rendered}"
    );
    assert!(rendered.contains("report the degraded profile to the host operator"));
    assert!(!rendered.contains("colima stop"));
}

#[test]
fn colima_recovery_advice_matches_interactive_and_automated_callers() {
    assert_eq!(
        ColimaAdviceMode::for_caller(CallerContext {
            stdin_is_terminal: true,
            stdout_is_terminal: true,
            json_output: false,
            in_ci: false,
            in_managed_pane: false,
            prompt_allowed: true,
        }),
        ColimaAdviceMode::Interactive
    );
    for signals in [
        (false, true, false, false, false, true),
        (true, false, false, false, false, true),
        (true, true, true, false, false, true),
        (true, true, false, true, false, true),
        (true, true, false, false, true, true),
        (true, true, false, false, false, false),
    ] {
        assert_eq!(
            ColimaAdviceMode::for_caller(CallerContext {
                stdin_is_terminal: signals.0,
                stdout_is_terminal: signals.1,
                json_output: signals.2,
                in_ci: signals.3,
                in_managed_pane: signals.4,
                prompt_allowed: signals.5,
            }),
            ColimaAdviceMode::Automated
        );
    }
    let interactive = colima_profile_recovery_advice("dev", ColimaAdviceMode::Interactive);
    assert!(interactive.contains("colima stop --profile dev"));
    assert!(interactive.contains("stops every container on that profile"));

    let automated = colima_profile_recovery_advice("dev", ColimaAdviceMode::Automated);
    assert!(automated.contains("shared across checkouts"));
    assert!(automated.contains("must not stop or restart it"));
    assert!(automated.contains("report the degraded profile to the host operator"));
    assert!(!automated.contains("colima stop"));

    let interactive_force = colima_profile_force_stop_advice("dev", ColimaAdviceMode::Interactive);
    assert!(interactive_force.contains("colima stop -p dev --force"));
    assert!(interactive_force.contains("stops every container on the shared profile"));

    let automated_force = colima_profile_force_stop_advice("dev", ColimaAdviceMode::Automated);
    assert!(automated_force.contains("report the degraded profile to the host operator"));
    assert!(!automated_force.contains("colima stop"));
}

#[test]
fn runtime_readiness_probe_is_profile_scoped_nerdctl_info() {
    let args = colima_runtime_probe_args("dev");
    let rendered: Vec<_> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(rendered, vec!["nerdctl", "--profile", "dev", "--", "info"]);
}

#[test]
fn buildkit_readiness_probe_uses_profile_scoped_buildctl_workers() {
    let args = colima_buildkit_probe_args("dev");
    let rendered: Vec<_> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        rendered,
        vec![
            "ssh",
            "--profile",
            "dev",
            "--",
            "sudo",
            "-n",
            "buildctl",
            "debug",
            "workers"
        ]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn colima_starts_use_neutral_host_environment() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    drop(
        colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
            .expect("start profile"),
    );
    let recorded =
        fs::read_to_string(fixture.root.join("start-env")).expect("recorded start environment");
    let lines: Vec<_> = recorded.lines().collect();
    assert_eq!(lines[0], fixture.home.to_str().unwrap());
    assert_eq!(&lines[1..4], &["unset", "unset", "unset"]);
    assert_eq!(lines[4], fixture.colima_home.to_str().unwrap());

    fs::remove_file(fixture.root.join("start-env")).unwrap();
    let recovered = colima.with_lima_home(&fixture.lock_dir);
    recovered
        .recover_profile("dev", ColimaAdviceMode::Automated, &mut |_| {})
        .expect("recover profile");
    let recovered_env = fs::read_to_string(fixture.root.join("start-env")).unwrap();
    let lines: Vec<_> = recovered_env.lines().collect();
    assert_eq!(lines[0], fixture.home.to_str().unwrap());
    assert_eq!(&lines[1..4], &["unset", "unset", "unset"]);
    assert_eq!(lines[4], fixture.colima_home.to_str().unwrap());
    assert_eq!(lines[5], fixture.lock_dir.to_str().unwrap());
}

#[cfg(target_os = "macos")]
fn timed_start_fixture(status_marker: Option<&str>) -> (ManagedProfileFixture, Colima) {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("start-timeout");
    if let Some(marker) = status_marker {
        fixture.state(marker);
    }
    let colima = fixture
        .colima()
        .with_start_timeout_for_tests(Duration::from_secs(1));
    (fixture, colima)
}

#[cfg(target_os = "macos")]
#[test]
fn timed_out_managed_start_uses_running_status_and_reaps_the_client() {
    assert_eq!(COLIMA_START_TIMEOUT, Duration::from_secs(180));
    let (fixture, colima) = timed_start_fixture(Some("start-timeout-running"));

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("a running profile survives the start client timeout");

    assert!(report.started);
    assert!(
        report.warnings.iter().any(|warning| {
            warning.contains("colima start timed out") && warning.contains("is running")
        }),
        "the report records the timed-out start: {:?}",
        report.warnings
    );
    let calls = fixture.calls();
    let start = calls
        .iter()
        .position(|call| call.starts_with("start "))
        .expect("the start command ran");
    assert!(
        calls[start + 1..]
            .iter()
            .any(|call| call == "status --profile dev"),
        "status is checked after the timed-out start: {calls:#?}"
    );
    assert!(fixture.has_state("start-entered"));
    let start_pid = fs::read_to_string(fixture.root.join("start-pid")).expect("start PID");
    let start_still_running = Command::new("/bin/kill")
        .args(["-0", start_pid.trim()])
        .status()
        .expect("probe start child")
        .success();
    assert!(
        !start_still_running && !fixture.has_state("start-finished"),
        "the timed-out start child was killed and reaped rather than continuing in the background"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn timed_out_unmanaged_start_uses_running_status() {
    let (fixture, _) = timed_start_fixture(Some("start-timeout-running"));
    let colima = fixture
        .base_colima()
        .with_start_timeout_for_tests(Duration::from_secs(1));

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("a running unmanaged profile survives the start client timeout");

    assert!(report.started);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("timed out")));
}

#[cfg(target_os = "macos")]
#[test]
fn timed_out_start_with_stopped_broken_or_unknown_status_fails_with_status() {
    for (marker, expected_status) in [
        (None, "status is stopped"),
        (Some("start-timeout-broken"), "status is broken"),
        (Some("start-timeout-unknown"), "status is unknown"),
    ] {
        let (fixture, colima) = timed_start_fixture(marker);
        let error = colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
            .expect_err("a timed-out start without a confirmed running status fails");
        let message = error.to_string();
        assert!(message.contains("timed out"), "{message}");
        assert!(message.contains(expected_status), "{message}");
        assert!(fixture.has_state("start-entered"));
    }
}

#[cfg(target_os = "macos")]
fn stop_fixture_profile_for_degraded_start(
    fixture: &ManagedProfileFixture,
    colima: &Colima,
) -> usize {
    drop(
        colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
            .expect("create profile"),
    );
    fs::remove_file(fixture.root.join("running")).expect("stop the profile");
    fixture.calls().len()
}

#[cfg(target_os = "macos")]
#[test]
fn degraded_managed_start_repairs_the_socket_then_starts_units_in_place() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    let before = stop_fixture_profile_for_degraded_start(&fixture, &colima);
    fixture.state("degraded-start");

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("a DEGRADED start recovers in place");
    assert!(report.started);
    assert!(!report.profile_created_or_restarted);
    assert!(fixture.has_state("running"));
    assert!(
        !fixture.has_state("units-stopped"),
        "containerd and BuildKit were started"
    );

    let calls = fixture.calls();
    let phase = &calls[before..];
    let start = phase
        .iter()
        .position(|call| call.starts_with("start "))
        .expect("the degraded start ran");
    let repair = phase
        .iter()
        .position(|call| call.contains("ssh-auth.sock"))
        .expect("the guest symlink was repaired");
    let units = phase
        .iter()
        .position(|call| call.contains("systemctl start containerd buildkit"))
        .expect("containerd and BuildKit were started");
    assert!(start < repair && repair < units, "{phase:#?}");
    assert_eq!(
        phase
            .iter()
            .filter(|call| call.starts_with("start "))
            .count(),
        1,
        "the failed start is not retried: {phase:#?}"
    );
    assert!(
        !phase
            .iter()
            .any(|call| call.starts_with("stop ") || call.starts_with("restart ")),
        "the VM is never stopped or restarted: {phase:#?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn degraded_managed_start_without_a_live_agent_refuses_without_restarting_the_vm() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    let before = stop_fixture_profile_for_degraded_start(&fixture, &colima);
    fixture.state("degraded-start");
    fixture.state("no-live-agent");

    let Err(error) = colima.ensure_profile_running("dev", None, ColimaAdviceMode::Automated) else {
        panic!("a DEGRADED start with no live guest agent refuses");
    };
    let ColimaError::Refused { message, .. } = error else {
        panic!("expected a Refused error, got {error:?}");
    };
    assert!(
        message.contains("no live forwarded SSH-agent socket exists"),
        "{message}"
    );
    assert!(
        !message.contains("colima stop") && !message.contains("colima restart"),
        "a non-interactive caller is never told to stop or restart: {message}"
    );

    let calls = fixture.calls();
    let phase = &calls[before..];
    assert!(
        !phase.iter().any(|call| call.contains("systemctl")),
        "no unit start without a repaired agent: {phase:#?}"
    );
    assert!(
        !phase
            .iter()
            .any(|call| call.starts_with("stop ") || call.starts_with("restart ")),
        "the VM is never stopped or restarted: {phase:#?}"
    );
    assert!(fixture.has_state("units-stopped"));
}

#[cfg(target_os = "macos")]
#[test]
fn managed_profile_lifecycle_creates_starts_warns_then_reuses() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    const MANAGED_START: &str = "start --profile dev --runtime containerd --ssh-agent --memory 32 --mount-inotify=false --dns 1.1.1.1 --dns 8.8.8.8";

    // Phase 1: an absent profile is created with the managed arguments.
    let (report, guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("create profile");
    assert!(report.started);
    assert!(report.profile_created_or_restarted);
    assert!(fixture.has_state("running"));
    let calls = fixture.calls();
    assert!(
        calls.contains(&MANAGED_START.to_owned()),
        "the create start carries the managed runtime, memory and dns arguments: {calls:#?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("stop ")),
        "a missing profile is created, never stopped: {calls:#?}"
    );

    drop(guard);

    // Phase 2: a stopped profile is started, not recreated.
    fs::remove_file(fixture.root.join("running")).expect("stop the profile");
    let (report, guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("start profile");
    assert!(report.started);
    assert!(!report.profile_created_or_restarted);
    assert!(fixture.has_state("running"));
    let calls = fixture.calls();
    let starts: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("start "))
        .collect();
    assert_eq!(starts, [MANAGED_START, MANAGED_START], "{calls:#?}");
    assert!(
        !calls.iter().any(|call| call.starts_with("stop ")),
        "a stopped profile is started, never stopped or recreated: {calls:#?}"
    );

    drop(guard);

    // Phase 3: a drifted running profile is never stopped or restarted,
    // its config is rewritten to the managed settings so the operator's own
    // `colima restart dev` applies them, and an actionable warning is returned.
    fixture.write_colima_config("forwardAgent: false\n");
    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("reuse profile");
    assert!(!report.started);
    assert!(!report.profile_created_or_restarted);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("SSH agent forwarding")
                && warning.contains("colima restart dev")),
        "drifted running profile must return an actionable warning: {:?}",
        report.warnings
    );
    let config =
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("managed config");
    assert!(config.contains("forwardAgent: true"), "{config}");

    // Phase 4: with the config now aligned, a further ensure reuses the
    // running profile without a restart or warnings.
    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("reuse profile");
    assert!(!report.started);
    assert!(!report.profile_created_or_restarted);
    assert!(
        report.warnings.is_empty(),
        "aligned profile emits no warnings: {:?}",
        report.warnings
    );

    let calls = fixture.calls();
    let starts: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("start "))
        .collect();
    assert_eq!(starts, [MANAGED_START, MANAGED_START], "{calls:#?}");
    assert!(
        !calls.iter().any(|call| call.starts_with("stop ")),
        "the shared profile is never stopped: {calls:#?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn colima_running_release_profile_with_empty_runtime_reports_remedy() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.state("release-profile");
    fixture.state("runtime-empty");
    let colima = fixture.colima();
    let error = colima
        .ensure_profile_running("release", None, ColimaAdviceMode::Automated)
        .expect_err("runtime record loss must stop before starting or waiting");
    let message = error.to_string();
    assert!(message.contains("shared across checkouts"), "{message}");
    assert!(
        message.contains("report the degraded profile to the host operator"),
        "{message}"
    );
    assert!(!message.contains("colima stop"), "{message}");
    let calls = fixture.calls();
    assert_eq!(
        calls,
        ["status --profile release", "list --json"],
        "{calls:?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn running_release_profile_passes_at_8_gib_and_refuses_at_2_gib() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.state("small");
    fixture.state("release-profile");
    let colima = fixture.colima();
    fixture.write_colima_profile_config("release", "memory: 8\nforwardAgent: true\n");

    drop(
        colima
            .ensure_profile_running("release", None, ColimaAdviceMode::Automated)
            .expect("running release profile meets the 8 GiB floor"),
    );

    fs::remove_file(fixture.root.join("small")).expect("set below-floor memory");
    fixture.state("under-floor");
    fixture.write_colima_profile_config("release", "memory: 2\nforwardAgent: true\n");
    let error = colima
        .ensure_profile_running("release", None, ColimaAdviceMode::Automated)
        .expect_err("running release profile below the floor refuses");
    let message = error.to_string();
    assert!(message.contains("running with 2GiB RAM"), "{message}");
    assert!(message.contains("requires 8GiB"), "{message}");
    assert!(message.contains("colima restart release"), "{message}");
    assert!(message.contains("did not restart"), "{message}");
}

#[cfg(target_os = "macos")]
#[test]
fn running_default_profile_passes_at_its_plan_and_refuses_below_it() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    let colima = fixture.colima();
    let plan = colima
        .resources("dev", None)
        .expect("dev profile has a managed resource plan");
    fixture.write_colima_config(&format!(
        "memory: {}\nforwardAgent: true\n",
        plan.memory_gib
    ));

    drop(
        colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
            .expect("running dev profile meets its host-derived memory plan"),
    );

    fixture.state("under-floor");
    fixture.write_colima_config("memory: 2\nforwardAgent: true\n");
    let error = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect_err("running dev profile below its plan refuses");
    let message = error.to_string();
    assert!(message.contains("running with 2GiB RAM"), "{message}");
    assert!(
        message.contains(&format!("requires {}GiB", plan.memory_gib)),
        "{message}"
    );
    assert!(message.contains("colima restart dev"), "{message}");
    assert!(message.contains("did not restart"), "{message}");
}

#[cfg(target_os = "macos")]
#[test]
fn no_change_verifies_without_touching_anything() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    let no_change_refusal = |error: ColimaError, reason: &str| match error {
        ColimaError::Refused { operation, message } => {
            assert_eq!(operation, "Colima profile no-change check");
            assert!(
                message.starts_with(&format!("Colima profile `dev` {reason}\n")),
                "expected summary line first, got: {message}"
            );
            assert!(
                message.contains("no-change mode refuses to start, create, restart, rewrite or unit-start the shared profile"),
                "expected refusal explanation, got: {message}"
            );
            assert!(
                message.contains("\nnext: "),
                "expected next line, got: {message}"
            );
        }
        other => panic!("expected the no-change refusal, got {other}"),
    };

    // Phase 1: an absent profile is refused without starting it.
    let absent = colima
        .verify_profile_no_change("dev", ColimaAdviceMode::Automated)
        .expect_err("absent profile refuses");
    no_change_refusal(absent, "is not running");

    // Phase 2: a listed-but-stopped profile is refused the same way.
    fixture.state("listed");
    let stopped = colima
        .verify_profile_no_change("dev", ColimaAdviceMode::Automated)
        .expect_err("stopped profile refuses");
    no_change_refusal(stopped, "is not running");
    assert!(!fixture.has_state("running"));

    // Phase 3: a configured running profile is reused without any write.
    fixture.state("running");
    fixture.write_colima_config("forwardAgent: true\n");
    let report = colima
        .verify_profile_no_change("dev", ColimaAdviceMode::Automated)
        .expect("reuse profile");
    assert_eq!(report, ColimaEnsureReport::default());
    let config =
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("managed config");
    assert_eq!(config, "forwardAgent: true\n");

    // Phase 4: drifted managed settings are refused without rewriting them.
    fixture.write_colima_config("forwardAgent: false\n");
    let error = colima
        .verify_profile_no_change("dev", ColimaAdviceMode::Automated)
        .expect_err("drifted settings refuse");
    no_change_refusal(
        error,
        "has managed settings that differ from the declared plan",
    );
    let config =
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("unchanged config");
    assert_eq!(
        config, "forwardAgent: false\n",
        "no-change never rewrites settings"
    );

    // Across all four phases nothing was started, stopped, restarted or deleted.
    let calls = fixture.calls();
    assert!(
        !calls.iter().any(|call| call.starts_with("start ")
            || call.starts_with("stop ")
            || call.starts_with("restart ")
            || call.starts_with("delete ")),
        "no-change never starts or creates the profile: {calls:#?}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn colima_liveness_probes_colima_status_and_respects_expired_deadline() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    let colima = fixture.colima();

    assert!(colima
        .is_running_with_deadline("dev", None)
        .expect("colima liveness"));
    let calls = fixture.calls();
    assert!(
        calls.iter().any(|call| call == "status --profile dev"),
        "{calls:#?}"
    );

    // An expired deadline refuses before spawning.
    fixture.clear_calls();
    let deadline = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("expired deadline");
    let error = colima
        .is_running_with_deadline("dev", Some(deadline))
        .expect_err("an expired deadline must refuse before spawning");
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(
        fixture.calls().is_empty(),
        "an expired deadline never spawns: {:#?}",
        fixture.calls()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn interactive_idle_running_managed_profile_migrates_mount_inotify_false() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.write_colima_config("memory: 32\nforwardAgent: true\nmountInotify: true\n");
    let colima = fixture.colima();

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
        .expect("idle running profile should migrate");

    assert!(report.started);
    assert!(!report.profile_created_or_restarted);
    let calls = fixture.calls();
    assert_eq!(
        calls,
        [
            "status --profile dev",
            "nerdctl --profile dev -- ps -q",
            "stop --profile dev",
            "start --profile dev --runtime containerd --ssh-agent --memory 32 --mount-inotify=false --dns 1.1.1.1 --dns 8.8.8.8",
            "nerdctl --profile dev -- info",
            "ssh --profile dev -- sudo -n buildctl debug workers",
        ],
        "{calls:#?}"
    );
    assert_eq!(
        colima.profile_mount_inotify("dev"),
        Some(false),
        "colima.yaml must be rewritten to mountInotify: false"
    );
    let recorded =
        fs::read_to_string(fixture.root.join("start-env")).expect("recorded start environment");
    assert_eq!(
        recorded.lines().next(),
        Some(fixture.home.to_str().unwrap()),
        "migrated start must use neutral $HOME"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn interactive_busy_or_unlisted_running_profile_skips_mount_inotify_migration() {
    let original = "memory: 32\nforwardAgent: true\nmountInotify: true\n";

    for marker in ["ps-running", "ps-fails"] {
        let fixture = ManagedProfileFixture::new();
        fixture.state("listed");
        fixture.state("running");
        fixture.state(marker);
        fixture.write_colima_config(original);
        let colima = fixture.colima();

        let (report, _guard) = colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
            .expect("busy or failed ps must reuse profile without restart");

        assert!(!report.started, "{marker}");
        assert!(!report.profile_created_or_restarted, "{marker}");
        let calls = fixture.calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.starts_with("stop ") || call.starts_with("start ")),
            "{marker}: must not stop or restart: {calls:#?}"
        );
        assert!(
            calls.contains(&"nerdctl --profile dev -- ps -q".to_owned()),
            "{marker}: {calls:#?}"
        );
        let config =
            fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config");
        assert_eq!(
            config, original,
            "{marker}: colima.yaml must remain untouched"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn pty_opt_out_defers_running_profile_mount_inotify_migration() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    let original = "memory: 32\nforwardAgent: true\nmountInotify: true\n";
    fixture.write_colima_config(original);
    let colima = fixture.colima();

    let (report, _guard) = colima
        .ensure_profile_running(
            "dev",
            None,
            ColimaAdviceMode::for_caller(CallerContext {
                stdin_is_terminal: true,
                stdout_is_terminal: true,
                json_output: false,
                in_ci: false,
                in_managed_pane: false,
                prompt_allowed: false,
            }),
        )
        .expect("a PTY opt-out must reuse the profile without migration");

    assert!(!report.started);
    assert!(!report.profile_created_or_restarted);
    let calls = fixture.calls();
    assert_eq!(
        calls,
        [
            "status --profile dev",
            "list --json",
            "nerdctl --profile dev -- info",
            "ssh --profile dev -- sudo -n buildctl debug workers",
        ],
        "automated mode must not run ps -q, stop, or start: {calls:#?}"
    );
    let config =
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config");
    assert_eq!(
        config, original,
        "automated mode must leave colima.yaml untouched"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn running_profile_already_mount_inotify_false_skips_ps_with_zero_extra_calls() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.write_colima_config("memory: 32\nforwardAgent: true\nmountInotify: false\n");
    let colima = fixture.colima();

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
        .expect("already migrated profile should reuse cleanly");

    assert!(!report.started);
    assert!(!report.profile_created_or_restarted);
    let calls = fixture.calls();
    assert_eq!(
        calls,
        [
            "status --profile dev",
            "list --json",
            "nerdctl --profile dev -- info",
            "ssh --profile dev -- sudo -n buildctl debug workers",
        ],
        "must skip ps -q, stop, and start: {calls:#?}"
    );

    // Missing config (`None`) and unmanaged profile (`custom` even with
    // `mountInotify: true`) also skip ps -q, stop, and start.
    fs::remove_file(fixture.colima_home.join("dev/colima.yaml")).expect("remove config");
    fixture.clear_calls();
    let (missing_report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
        .expect("missing config reuses without migration calls");
    assert!(!missing_report.started);
    assert!(
        !fixture.calls().iter().any(|call| call.contains("ps -q")
            || call.starts_with("stop ")
            || call.starts_with("start ")),
        "missing config must skip migration calls: {:#?}",
        fixture.calls()
    );

    let unmanaged_cfg = "memory: 4\nmountInotify: true\n";
    fixture.write_colima_profile_config("custom", unmanaged_cfg);
    fixture.clear_calls();
    let (unmanaged_report, _guard) = colima
        .ensure_profile_running("custom", None, ColimaAdviceMode::Interactive)
        .expect("unmanaged profile reuses without migration calls");
    assert!(!unmanaged_report.started);
    assert!(
        !fixture.calls().iter().any(|call| call.contains("ps -q")
            || call.starts_with("stop ")
            || call.starts_with("start ")),
        "unmanaged profile must skip migration calls: {:#?}",
        fixture.calls()
    );
    assert_eq!(
        fs::read_to_string(fixture.colima_home.join("custom/colima.yaml"))
            .expect("read unmanaged config"),
        unmanaged_cfg
    );
}

#[cfg(target_os = "macos")]
#[test]
fn unreadable_declared_mounts_warn_without_rewriting_or_restarting() {
    for (inotify, forwarding) in [(false, true), (false, false), (true, false)] {
        let fixture = ManagedProfileFixture::new();
        fixture.state("listed");
        fixture.state("running");
        let original = format!(
            "memory: 32\nforwardAgent: {forwarding}\nmountInotify: {inotify}\nmounts:\n  - location: /work\n    mountPoint: /srv/work\n    writable: true\n"
        );
        fixture.write_colima_config(&original);
        let mut profile = dev_profile();
        profile.mounts = Some(vec![super::ColimaProfileMount {
            location: "/work".into(),
            writable: true,
        }]);
        let colima = fixture.base_colima().with_managed(profile).unwrap();
        let (report, _guard) = colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
            .expect("reuse the running VM");

        assert!(!report.started);
        assert!(
            report.warnings.iter().any(|warning| {
                warning.contains("colima.yaml") && warning.contains("compare the mounts")
            }),
            "{:?}",
            report.warnings
        );
        let error = colima
            .verify_profile_no_change("dev", ColimaAdviceMode::Automated)
            .expect_err("unreadable mounts cannot be verified");
        assert!(error
            .to_string()
            .contains("check the mounts in colima.yaml"));
        assert_eq!(
            fs::read_to_string(colima.config_path("dev").unwrap()).unwrap(),
            original,
        );
        assert!(fixture
            .calls()
            .iter()
            .all(|call| { !call.starts_with("stop ") && !call.starts_with("start ") }));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn busy_or_locked_running_profiles_report_drift_without_rewriting_yaml() {
    for (busy, locked, inventory_fails) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        let fixture = ManagedProfileFixture::new();
        fixture.state("listed");
        fixture.state("running");
        if busy {
            fixture.state("ps-running");
        }
        if inventory_fails {
            fixture.state("ps-fails");
        }
        let original = "# keep this comment\nmemory: 32\nforwardAgent: false\nmountInotify: false\nmounts: [/workspace:w]\n";
        fixture.write_colima_config(original);
        let colima = fixture.colima();
        let legacy_guard = locked.then(|| {
            fs::create_dir_all(&fixture.lock_dir).expect("legacy lock directory");
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(fixture.lock_dir.join("dev.lock"))
                .expect("open legacy lock");
            // SAFETY: the fixture holds this open descriptor until ensure completes.
            assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) }, 0);
            file
        });

        let (report, guard) = colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
            .expect("reuse the ready VM");
        assert!(!report.started);
        assert!(guard.is_locked());
        assert!(
            report.warnings.iter().any(|warning| {
                warning.contains("SSH agent forwarding")
                    && warning.contains("leaving colima.yaml untouched")
            }),
            "{:?}",
            report.warnings
        );
        assert_eq!(
            fs::read_to_string(colima.config_path("dev").unwrap()).unwrap(),
            original
        );
        assert!(!fixture
            .calls()
            .iter()
            .any(|call| call.starts_with("start ") || call.starts_with("stop ")));
        drop(legacy_guard);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn deferred_mount_inotify_migration_preserves_colima_yaml_on_concurrent_drift() {
    // Concurrent SSH-agent drift (`forwardAgent: false`) with `mountInotify: true`:
    // automated mode and interactive busy/failed ps-q must NOT rewrite `colima.yaml`.
    let drifted_ssh = "memory: 32\nforwardAgent: false\nmountInotify: true\n";
    for (mode, marker) in [
        (ColimaAdviceMode::Automated, None),
        (ColimaAdviceMode::Interactive, Some("ps-running")),
        (ColimaAdviceMode::Interactive, Some("ps-fails")),
    ] {
        let fixture = ManagedProfileFixture::new();
        fixture.state("listed");
        fixture.state("running");
        if let Some(marker) = marker {
            fixture.state(marker);
        }
        fixture.write_colima_config(drifted_ssh);
        let colima = fixture.colima();

        let (report, _guard) = colima
            .ensure_profile_running("dev", None, mode)
            .expect("deferred migration with concurrent SSH drift reuses safely");

        assert!(!report.started, "{mode:?} {marker:?}");
        assert!(!report.profile_created_or_restarted, "{mode:?} {marker:?}");
        assert_eq!(
            fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config"),
            drifted_ssh,
            "{mode:?} {marker:?}: deferred migration must preserve live mountInotify: true and not rewrite colima.yaml"
        );
        assert_eq!(
            colima.profile_mount_inotify("dev"),
            Some(true),
            "{mode:?} {marker:?}: doctor must still observe mountInotify: true"
        );
    }

    // Concurrent memory-floor drift (`memory: 2` + `mountInotify: true`):
    // automated mode refuses on RAM floor without rewriting `colima.yaml`.
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.state("under-floor");
    let drifted_mem = "memory: 2\nforwardAgent: true\nmountInotify: true\n";
    fixture.write_colima_config(drifted_mem);
    let colima = fixture.colima();

    let error = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect_err("under-floor RAM still refuses when migration is deferred");
    assert!(
        error.to_string().contains("running with 2GiB RAM"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config"),
        drifted_mem,
        "memory-floor refusal during deferred migration must leave colima.yaml untouched"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn concurrent_bringup_guard_prevents_interactive_mount_inotify_stop() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    let original = "memory: 32\nforwardAgent: true\nmountInotify: true\n";
    fixture.write_colima_config(original);
    let colima = fixture.colima();

    // Simulate another checkout holding the shared bring-up guard between
    // ensure and container bring-up (0 containers visible yet).
    let bringup_guard = colima
        .acquire_bringup_guard("dev")
        .expect("acquire shared bring-up guard");
    assert!(bringup_guard.is_locked());

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
        .expect("interactive ensure should defer while another bring-up holds guard");

    assert!(!report.started);
    assert!(!report.profile_created_or_restarted);
    let calls = fixture.calls();
    assert!(
        !calls.iter().any(|call| call.contains("ps -q")
            || call.starts_with("stop ")
            || call.starts_with("start ")),
        "contended bring-up lock must defer without stopping or restarting: {calls:#?}"
    );
    assert_eq!(
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config"),
        original,
        "contended bring-up lock must leave colima.yaml untouched"
    );
    drop(bringup_guard);
}

#[cfg(target_os = "macos")]
#[test]
fn interactive_migration_serializes_concurrent_bringup_until_restart_completes() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.state("pause-on-stop");
    fixture.write_colima_config("memory: 32\nforwardAgent: true\nmountInotify: true\n");
    let colima = fixture.colima();
    let root = fixture.root.clone();

    let colima_worker = colima.clone();
    let migrator = std::thread::spawn(move || {
        colima_worker.ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
    });

    // Wait until the migrator holds the exclusive lock inside `colima stop`.
    while !root.join("stop-entered").is_file() {
        assert!(
            !migrator.is_finished(),
            "migrator finished before colima stop: {:?}",
            fixture.calls()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Start a concurrent automated bring-up on the same profile; it must block
    // on the shared profile lock until migration finishes `colima start`, rather
    // than proceeding while `colima stop` is stopping the VM.
    let colima_bringup = colima.clone();
    let (tx_contended, rx_contended) = std::sync::mpsc::channel();
    let bringup = std::thread::spawn(move || {
        super::lock::SHARED_LOCK_CONTENDED.set(Some(tx_contended));
        colima_bringup.ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
    });

    let contention = rx_contended.recv();
    let migration_paused = !migrator.is_finished();
    let calls_while_paused = fixture.calls();

    // Release `colima stop` so migration completes `prepare` + `colima start`.
    fixture.state("release-stop");
    let migration = migrator.join().expect("migrator thread");
    let bringup = bringup.join().expect("bring-up thread");

    contention.expect("bring-up contends for the profile lock");
    assert!(
        migration_paused,
        "migrator should still be paused inside stop"
    );
    assert_eq!(
        calls_while_paused,
        [
            "status --profile dev",
            "nerdctl --profile dev -- ps -q",
            "stop --profile dev",
        ],
        "concurrent bring-up must wait behind exclusive migration lock: {calls_while_paused:#?}"
    );

    let (mig_report, _mig_guard) = migration.expect("migrator succeeds");
    assert!(mig_report.started);

    let (bringup_report, _bringup_guard) =
        bringup.expect("concurrent bring-up succeeds after migration");
    assert!(
        !bringup_report.started,
        "concurrent bring-up should reuse the freshly migrated VM"
    );
    assert_eq!(colima.profile_mount_inotify("dev"), Some(false));
}

/// Proves cross-process adoption compatibility: a second OS process holding an
/// exclusive `flock` on the legacy Effigy lock path
/// (`<colima_home>/.effigy-profile-locks/<profile>.lock`) blocks Barge's
/// `acquire_bringup_guard` and `ensure_profile_running` until the second
/// process releases the lock.
#[cfg(target_os = "macos")]
#[test]
fn second_process_holding_legacy_lock_blocks_barge_until_released() {
    const CHILD_LOCK_PATH: &str = "BARGE_TEST_LEGACY_LOCK_HOLDER";
    if let Some(lock_path) = std::env::var_os(CHILD_LOCK_PATH) {
        let path = PathBuf::from(lock_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("child mkdir lock dir");
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .expect("child open legacy lock");
        // SAFETY: `file` is a valid open descriptor owned by this process.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        assert_eq!(rc, 0, "child acquired exclusive flock");
        let mut stdout = std::io::stdout().lock();
        // Serial libtest prints the test name without a trailing newline.
        writeln!(stdout, "\nLOCKED").expect("signal parent");
        stdout.flush().expect("flush signal");
        drop(stdout);
        // Hold the lock until the parent closes stdin.
        let mut buf = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut buf);
        return;
    }

    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.write_colima_config("memory: 32\nforwardAgent: true\nmountInotify: false\n");
    let colima = fixture.colima();

    // Independently construct the legacy Effigy lock path.
    let legacy_lock_path = fixture
        .colima_home
        .join(".effigy-profile-locks")
        .join("dev.lock");

    let mut child = Command::new(std::env::current_exe().expect("current_exe"))
        .args([
            "--exact",
            "colima::runtime_tests::second_process_holding_legacy_lock_blocks_barge_until_released",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_LOCK_PATH, &legacy_lock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn legacy lock holder");

    let child_stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(child_stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read child ready");
        assert!(n > 0, "child exited before acquiring lock");
        if line.trim() == "LOCKED" {
            break;
        }
    }

    // Barge must block on the legacy lock while the second process holds it.
    let (tx_contended, rx_contended) = std::sync::mpsc::channel();
    let colima_waiter = colima.clone();
    let waiter = std::thread::spawn(move || {
        super::lock::SHARED_LOCK_CONTENDED.set(Some(tx_contended));
        colima_waiter.ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
    });

    let contention = rx_contended.recv();
    let waiting = !waiter.is_finished();
    let calls_while_locked = fixture.calls();

    // Release the second process's lock by closing its stdin.
    drop(child.stdin.take());
    let status = child.wait().expect("wait for child");
    let result = waiter.join().expect("waiter thread");

    contention.expect("bring-up contends for the legacy lock");
    assert!(
        waiting,
        "Barge must wait while the second process holds the legacy lock"
    );
    assert!(
        calls_while_locked.is_empty(),
        "Barge must not invoke colima before acquiring the legacy lock: {calls_while_locked:#?}"
    );
    assert!(status.success(), "lock-holder child exited cleanly");

    let (report, guard) = result.expect("ensure succeeds after lock release");
    assert!(!report.started);
    assert!(guard.is_locked());
}

#[cfg(target_os = "macos")]
#[test]
fn unknown_status_on_running_profile_refuses_without_rewriting_colima_yaml() {
    let original = "memory: 32\nforwardAgent: true\nmountInotify: true\n";

    // Case 1: status probe fails with unknown output while `colima list` shows Running.
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.state("status-unknown");
    fixture.write_colima_config(original);
    let colima = fixture.colima();

    let error = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect_err("unknown status on a running profile must refuse");
    assert!(
        matches!(error, ColimaError::Refused { .. }),
        "expected Refused, got {error:?}"
    );
    assert_eq!(
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config"),
        original,
        "unknown status must never rewrite colima.yaml"
    );
    let calls = fixture.calls();
    assert!(
        !calls
            .iter()
            .any(|call| call.starts_with("start ") || call.starts_with("stop ")),
        "unknown status must never start or stop the VM: {calls:#?}"
    );

    // Case 2: both status probe and `colima list` fail.
    let fixture = ManagedProfileFixture::new();
    fixture.state("status-unknown");
    fixture.state("list-fails");
    fixture.write_colima_config(original);
    let colima = fixture.colima();

    let error = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
        .expect_err("unknown status with failing list must refuse");
    assert!(
        matches!(error, ColimaError::Refused { .. }),
        "expected Refused, got {error:?}"
    );
    assert_eq!(
        fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config"),
        original,
        "unproven status must leave colima.yaml untouched"
    );
    let calls = fixture.calls();
    assert!(
        !calls
            .iter()
            .any(|call| call.starts_with("start ") || call.starts_with("stop ")),
        "unproven status must never start or stop the VM: {calls:#?}"
    );

    // Case 3: status probe fails and `colima list` reports a transitional,
    // unrecognized, or secret-bearing state (neither `Stopped` nor absent) ->
    // must refuse without touching `colima.yaml`, without starting/stopping,
    // and without leaking raw inventory status into Display or Debug.
    for state in [
        "Starting",
        "Unknown",
        "Broken",
        "SECRET_STATUS=inventory-leak-98765",
    ] {
        let fixture = ManagedProfileFixture::new();
        fixture.state("listed");
        fixture.state("status-unknown");
        fs::write(fixture.root.join("list-status"), state).expect("write list status");
        fixture.write_colima_config(original);
        let colima = fixture.colima();

        let error = colima
            .ensure_profile_running("dev", None, ColimaAdviceMode::Interactive)
            .expect_err("unrecognized inventory state must refuse");
        assert!(
            matches!(error, ColimaError::Refused { .. }),
            "{state}: expected Refused, got {error:?}"
        );
        let display = error.to_string();
        let debug = format!("{error:?}");
        assert!(
            !display.contains("SECRET_STATUS")
                && !display.contains("inventory-leak-98765")
                && !debug.contains("SECRET_STATUS")
                && !debug.contains("inventory-leak-98765"),
            "unrecognized inventory status must be redacted in diagnostics: display={display} debug={debug}"
        );
        assert_eq!(
            fs::read_to_string(fixture.colima_home.join("dev/colima.yaml")).expect("read config"),
            original,
            "{state}: unrecognized inventory state must leave colima.yaml untouched"
        );
        let calls = fixture.calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.starts_with("start ") || call.starts_with("stop ")),
            "{state}: unrecognized inventory state must never start or stop: {calls:#?}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn stopped_unmanaged_profile_starts_without_configuration_overrides_and_absent_refuses() {
    // Existing stopped unmanaged profile starts with bare
    // `colima start --profile custom --save-config=false` so Colima's default
    // config-save pre-run hook does not rewrite `colima.yaml`.
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("custom-profile");
    let original = "memory: 4\nforwardAgent: false\nmountInotify: true\n";
    fixture.write_colima_profile_config("custom", original);
    let colima = fixture.colima();

    let (report, _guard) = colima
        .ensure_profile_running("custom", None, ColimaAdviceMode::Interactive)
        .expect("stopped unmanaged profile starts cleanly");
    assert!(report.started);
    assert!(!report.profile_created_or_restarted);
    let calls = fixture.calls();
    assert!(
        calls.contains(&"start --profile custom --save-config=false".to_owned()),
        "unmanaged profile must start with --save-config=false and no configuration flags: {calls:#?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("start ")
            && (call.contains("--ssh-agent")
                || call.contains("--runtime")
                || call.contains("--dns")
                || call.contains("--memory")
                || call.contains("--mount-inotify"))),
        "unmanaged start must never pass config-mutating flags: {calls:#?}"
    );
    assert_eq!(
        fs::read_to_string(fixture.colima_home.join("custom/colima.yaml")).expect("read config"),
        original,
        "unmanaged colima.yaml must remain untouched"
    );

    // Absent unmanaged profile refuses without calling `colima start` or creating config.
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    let error = colima
        .ensure_profile_running("custom", None, ColimaAdviceMode::Interactive)
        .expect_err("absent unmanaged profile must refuse");
    assert!(
        matches!(error, ColimaError::Refused { .. }),
        "expected Refused, got {error:?}"
    );
    assert!(
        !fixture
            .calls()
            .iter()
            .any(|call| call.starts_with("start ")),
        "absent unmanaged profile must never run start: {:#?}",
        fixture.calls()
    );
    assert!(!fixture.colima_home.join("custom/colima.yaml").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn deferred_migration_and_unwritable_config_surface_actionable_warnings() {
    // Deferred migration + concurrent SSH drift returns both deferral and drift warnings.
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    let drifted = "memory: 32\nforwardAgent: false\nmountInotify: true\n";
    fixture.write_colima_config(drifted);
    let colima = fixture.colima();

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("deferred migration with drift reuses safely");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("deferring migration") && w.contains("mountInotify: true")),
        "expected deferral warning: {:?}",
        report.warnings
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("SSH agent forwarding")
                && w.contains("leaving colima.yaml untouched")),
        "expected deferred drift warning: {:?}",
        report.warnings
    );

    // Managed drift where writing `colima.yaml` fails surfaces the write failure in warnings.
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("running");
    fixture.write_colima_config("memory: 32\nforwardAgent: false\nmountInotify: false\n");
    let config_path = fixture.colima_home.join("dev/colima.yaml");
    let mut perms = fs::metadata(&config_path).expect("metadata").permissions();
    perms.set_mode(0o444);
    fs::set_permissions(&config_path, perms).expect("chmod read-only");
    let colima = fixture.colima();

    let (report, _guard) = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect("read-only config still reuses running profile with warning");
    // Restore write permission so tempdir cleanup succeeds cleanly.
    let mut restore = fs::metadata(&config_path).expect("metadata").permissions();
    restore.set_mode(0o644);
    fs::set_permissions(&config_path, restore).expect("restore writable");

    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("SSH agent forwarding")
                && w.contains("failed to write managed config")),
        "unwritable config must report both drift and write failure: {:?}",
        report.warnings
    );
}

#[cfg(target_os = "macos")]
#[test]
fn failed_colima_commands_keep_display_concise_and_expose_control_output() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("listed");
    fixture.state("secret-start-fail");
    let colima = fixture.colima();

    let error = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect_err("failing start must return error");
    let display = error.to_string();
    let debug = format!("{error:?}");
    assert!(display.contains("exit code 7"), "{display}");
    for secret in ["SECRET_TOKEN", "stdout-secret-12345", "stderr-secret-67890"] {
        assert!(
            !display.contains(secret),
            "Display leaked {secret}: {display}"
        );
        assert!(
            debug.contains(secret),
            "Debug should expose bounded command output: {debug}"
        );
    }

    // Display stays concise while structured diagnostics retain stderr.
    fixture.state("list-fails");
    let list_err = colima
        .list_profiles()
        .expect_err("failing list returns error");
    let list_display = list_err.to_string();
    let list_debug = format!("{list_err:?}");
    assert!(!list_display.contains("list-secret-999"), "{list_display}");
    assert!(list_debug.contains("list-secret-999"), "{list_debug}");

    // Degraded start still detects DEGRADED + ssh-auth.sock alongside a secret,
    // and if recovery refuses, the secret still never leaks.
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    let _ = stop_fixture_profile_for_degraded_start(&fixture, &colima);
    fixture.state("degraded-start");
    fixture.state("no-live-agent");
    let degraded_err = colima
        .ensure_profile_running("dev", None, ColimaAdviceMode::Automated)
        .expect_err("degraded start without live agent refuses");
    let degraded_display = degraded_err.to_string();
    let degraded_debug = format!("{degraded_err:?}");
    assert!(
        degraded_display.contains("no live forwarded SSH-agent socket exists"),
        "{degraded_display}"
    );
    assert!(
        !degraded_display.contains("degraded-secret-42")
            && !degraded_debug.contains("degraded-secret-42"),
        "degraded refusal must never leak secret output"
    );
}

#[test]
fn non_macos_host_gate_refuses_operations() {
    assert!(require_macos_host("macos", "colima ensure").is_ok());
    let err = require_macos_host("linux", "colima ensure")
        .expect_err("linux must be rejected by the macOS-only host gate");
    assert!(
        matches!(
            err,
            ColimaError::UnsupportedPlatform {
                operation: "colima ensure"
            }
        ),
        "expected UnsupportedPlatform, got {err:?}"
    );
    assert_eq!(err.to_string(), "colima ensure is only supported on macOS");
}

#[cfg(not(target_os = "macos"))]
#[test]
fn non_macos_host_operations_refuse_without_spawning_colima() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    assert!(matches!(
        colima.ensure_profile_running("dev", None, ColimaAdviceMode::Automated),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(matches!(
        colima.list_profiles(),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(matches!(
        colima.is_running("dev"),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(matches!(
        colima.stop_profile("dev"),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(matches!(
        colima.acquire_bringup_guard("dev"),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(colima.prepare("dev", None).is_err());
    assert!(matches!(
        colima.start_invocation("dev", None, Duration::from_secs(1)),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(!fixture.colima_home.join("dev/colima.yaml").exists());
    assert!(
        fixture.calls().is_empty(),
        "non-macOS calls must never spawn colima: {:#?}",
        fixture.calls()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn explicit_repair_and_reset_stop_gracefully_and_report_each_phase() {
    use super::ColimaRecoveryPhase::*;

    let fixture = ManagedProfileFixture::new();
    fixture.state("running");
    let colima = fixture.colima().with_lima_home(fixture.root.join("lima"));
    let mode = ColimaAdviceMode::Automated;
    let mut phases = Vec::new();
    let mut progress = |phase| {
        assert!(
            super::lock::ProfileLock::try_acquire_exclusive(&fixture.lock_dir, "dev")
                .unwrap()
                .is_none(),
            "the lifecycle lock covers the {phase:?} phase"
        );
        phases.push(phase);
    };
    let recovered = colima.recover_profile("dev", mode, &mut progress).unwrap();
    assert_eq!(recovered.profile, "dev");
    assert!(recovered.steps.last().unwrap().contains("is healthy"));
    assert!(fixture.has_state("running"));
    let reset = colima.reset_profile("dev", mode, &mut progress).unwrap();
    assert_eq!(reset.profile, "dev");
    assert!(reset.steps.last().unwrap().contains("fully stopped"));
    assert!(!fixture.has_state("running"));
    assert_eq!(
        phases,
        [
            Stopping,
            TerminatingProcesses,
            VerifyingStopped,
            Configuring,
            Restarting,
            VerifyingHealth,
            Stopping,
            TerminatingProcesses,
            VerifyingStopped,
        ]
    );
    let calls = fixture.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|call| *call == "stop --profile dev")
            .count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("start --profile dev "))
            .count(),
        1,
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.contains("--force")),
        "{calls:?}"
    );
    assert!(
        super::lock::ProfileLock::try_acquire_exclusive(&fixture.lock_dir, "dev")
            .unwrap()
            .is_some()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn explicit_recovery_refuses_running_and_reset_refuses_unknown_without_starting() {
    let fixture = ManagedProfileFixture::new();
    fixture.state("running");
    fixture.state("stop-stays-running");
    let colima = fixture.colima().with_lima_home(fixture.root.join("lima"));
    let mode = ColimaAdviceMode::Automated;
    let error = colima
        .recover_profile("dev", mode, &mut |_| {})
        .unwrap_err()
        .to_string();
    assert!(error.contains("profile is still running"), "{error}");
    assert!(!error.contains("colima stop"), "{error}");

    fixture.state("status-unknown");
    let error = colima
        .reset_profile("dev", mode, &mut |_| {})
        .unwrap_err()
        .to_string();
    assert!(error.contains("Colima stop status is unproven"), "{error}");
    assert!(
        !error.contains("status unavailable"),
        "raw subprocess output leaked"
    );

    fixture.state("runtime-empty");
    let error = colima
        .reset_profile("dev", mode, &mut |_| {})
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("profile status is unavailable (empty runtime)"),
        "{error}"
    );
    assert!(fixture
        .calls()
        .iter()
        .all(|call| !call.starts_with("start ")));
}

#[cfg(target_os = "macos")]
#[test]
fn explicit_recovery_retries_once_for_an_empty_runtime() {
    use super::ColimaRecoveryPhase::*;

    let fixture = ManagedProfileFixture::new();
    fixture.state("empty-runtime-after-first-start");
    fixture.state("clear-empty-runtime-at-start");
    let colima = fixture.colima().with_lima_home(fixture.root.join("lima"));
    let mode = ColimaAdviceMode::Automated;
    let mut phases = Vec::new();
    let report = colima
        .recover_profile("dev", mode, &mut |phase| phases.push(phase))
        .unwrap();
    let pass = [
        Stopping,
        TerminatingProcesses,
        VerifyingStopped,
        Configuring,
        Restarting,
        VerifyingHealth,
    ];
    assert_eq!(phases, [pass, pass].concat());
    assert!(report
        .steps
        .iter()
        .any(|step| step.contains("one deeper repair pass")));
    assert!(report.steps.last().unwrap().contains("is healthy"));

    // Two unhealthy restarts exhaust the recovery budget.
    fixture.clear_calls();
    fixture.state("runtime-empty");
    fs::remove_file(fixture.root.join("clear-empty-runtime-at-start")).unwrap();
    let error = colima
        .recover_profile("dev", mode, &mut |_| {})
        .unwrap_err();
    assert!(matches!(
        error,
        ColimaError::CommandFailed {
            operation: "colima status",
            status,
            ..
        } if status.code() == Some(1)
    ));
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|call| call.starts_with("start "))
            .count(),
        2
    );

    // Other start errors return immediately with concise Display.
    fixture.clear_calls();
    fixture.state("secret-start-fail");
    let error = colima
        .recover_profile("dev", mode, &mut |_| {})
        .unwrap_err();
    assert_eq!(error.to_string(), "colima start failed (exit code 7)");
    assert_eq!(
        fixture
            .calls()
            .iter()
            .filter(|call| call.starts_with("start "))
            .count(),
        1
    );
}

#[cfg(target_os = "macos")]
#[test]
fn explicit_recovery_checks_management_lock_and_exact_lima_home() {
    let fixture = ManagedProfileFixture::new();
    let lima_home = fixture.root.join("lima");
    let colima = fixture.colima().with_lima_home(&lima_home);
    let mode = ColimaAdviceMode::Automated;
    let mut unexpected_progress = |phase| panic!("unexpected recovery phase {phase:?}");
    let error = colima
        .reset_profile("custom", mode, &mut unexpected_progress)
        .unwrap_err();
    assert!(error.to_string().contains("not declared as managed"));

    let guard = colima.acquire_bringup_guard("dev").unwrap();
    let error = colima
        .recover_profile("dev", mode, &mut unexpected_progress)
        .unwrap_err();
    assert!(error.to_string().contains("active lifecycle lock"));
    assert!(fixture.calls().is_empty());
    drop(guard);

    let instance = lima_home.join("colima-dev");
    fs::create_dir_all(&instance).unwrap();
    fs::write(instance.join("ha.pid"), "invalid").unwrap();
    let error = colima.reset_profile("dev", mode, &mut |_| {}).unwrap_err();
    assert!(error.to_string().contains("ha.pid: invalid PID"));
    assert_eq!(fixture.calls(), ["stop --profile dev"]);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn explicit_recovery_is_macos_only() {
    let fixture = ManagedProfileFixture::new();
    let colima = fixture.colima();
    let mode = ColimaAdviceMode::Automated;
    let mut progress = |phase| panic!("unexpected recovery phase {phase:?}");
    assert!(matches!(
        colima.recover_profile("dev", mode, &mut progress),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(matches!(
        colima.reset_profile("dev", mode, &mut progress),
        Err(ColimaError::UnsupportedPlatform { .. })
    ));
    assert!(fixture.calls().is_empty());
}
