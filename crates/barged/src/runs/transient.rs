//! Podman calls as transient systemd user units.
//!
//! `barged`'s own unit sandboxes the daemon (no new privileges, private
//! namespaces, read-only home). Rootless podman cannot map its uid range from
//! inside that sandbox, so when [`HostEnv::transient_units`] is set (Linux) every
//! podman call starts a transient unit in the user manager instead. The unit runs
//! outside `barged`'s namespaces and carries no sandbox properties of its own.
//! `--pipe` relays stdio, and `--wait` keeps the `systemd-run` client alive until
//! the unit has ended, so the client's exit proves the unit is gone.
//!
//! Units are named with the `barge-run-` prefix. A run's unit shares its
//! container's name (`barge-run-cmd-<id>` or `barge-run-tc-<id>`). Short control
//! calls get `barge-run-ctl-<pid>-<n>`, unique across daemon restarts. Startup
//! reconciliation removes leftovers of either kind, plus containers that carry
//! [`OWNER_LABEL`].
//!
//! When `transient_units` is off (macOS launchd guests), podman runs directly.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use super::exec::HostEnv;

/// Prefix of every transient unit and container barged creates for runs.
pub(crate) const UNIT_PREFIX: &str = "barge-run-";

/// Label on every run container, so reconciliation never touches containers
/// barged did not start.
pub(crate) const OWNER_LABEL: &str = "io.barge.owner=barged";

/// How long systemd waits for a unit to stop before it kills the rest of it.
const STOP_TIMEOUT: &str = "15s";

/// How many times a container removal is retried before it is reported as
/// still present, and the pause between attempts.
const REMOVE_ATTEMPTS: u32 = 5;
const REMOVE_RETRY: Duration = Duration::from_millis(200);

/// Host variables forwarded to podman and to `systemd-run`, so rootless podman
/// can find its runtime dir, storage and session bus.
const PODMAN_HOST_PASSTHROUGH_VARS: &[&str] = &[
    "XDG_RUNTIME_DIR",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
    "CONTAINER_HOST",
    "CONTAINER_SSHKEY",
];

static CONTROL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Command for one podman call under transient unit `unit`. Callers append the
/// podman arguments.
pub(crate) fn podman(host: &HostEnv, unit: &str, description: &str) -> Command {
    let vars = forwarded_env(host);
    if host.transient_units {
        let mut cmd = Command::new("systemd-run");
        cmd.env_clear()
            .envs(vars.iter().map(|(key, value)| (key, value)))
            .args(systemd_run_args(unit, description, &vars));
        cmd
    } else {
        let mut cmd = Command::new("podman");
        cmd.env_clear()
            .envs(vars.iter().map(|(key, value)| (key, value)));
        cmd
    }
}

/// Command for a short podman control call under a fresh control unit.
pub(crate) fn podman_control(host: &HostEnv, description: &str) -> Command {
    let seq = CONTROL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let unit = format!("{UNIT_PREFIX}ctl-{}-{seq}", std::process::id());
    podman(host, &unit, description)
}

/// Exit code of one podman control call with no output, or `None` when it
/// could not run or was killed.
pub(crate) fn podman_exit(host: &HostEnv, description: &str, args: &[&str]) -> Option<i32> {
    podman_control(host, description)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
        .and_then(|status| status.code())
}

/// Stop `unit` through the user manager and wait for the stop job. A unit that is
/// not loaded yet is not an error here; callers check the state afterwards.
pub(crate) fn stop_unit(host: &HostEnv, unit: &str) {
    if !host.transient_units {
        return;
    }
    let _ = systemctl(host)
        .args(["stop", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnitActiveError {
    Missing { unit: String },
    CouldNotReport(String),
}

impl std::fmt::Display for UnitActiveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing { unit } => write!(
                formatter,
                "systemd no longer knows run unit {unit} (systemctl is-active exit 4)"
            ),
            Self::CouldNotReport(reason) => formatter.write_str(reason),
        }
    }
}

/// Whether `unit` is active. Exit 4 distinguishes a missing unit from a failed
/// query, so a caller that stopped it can account for `--collect`.
pub(crate) fn unit_active(
    host: &HostEnv,
    unit: &str,
) -> std::result::Result<bool, UnitActiveError> {
    if !host.transient_units {
        return Ok(false);
    }
    let status = systemctl(host)
        .args(["is-active", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            UnitActiveError::CouldNotReport(format!("cannot run systemctl: {error}"))
        })?;
    match status.code() {
        Some(0) => Ok(true),
        Some(3) => Ok(false),
        Some(4) => Err(UnitActiveError::Missing {
            unit: unit.to_string(),
        }),
        other => Err(UnitActiveError::CouldNotReport(format!(
            "systemctl could not report on {unit}: {other:?}"
        ))),
    }
}

/// Remove container `name` and confirm it is gone.
///
/// Absence is judged from `podman ps` output, never from an exit code. A
/// launcher failure (`systemd-run` exits 1 when it cannot start the unit) looks
/// like a plain exit 1, so a failed listing is an error here, not an absent
/// container. Fails when the container remains or when podman cannot say.
pub(crate) fn remove_container(host: &HostEnv, name: &str) -> std::result::Result<(), String> {
    for attempt in 1..=REMOVE_ATTEMPTS {
        // A failed removal is caught by the listing below, not by its exit code.
        let _ = podman_exit(host, "remove run container", &["rm", "--force", name]);
        let listed = podman_output(
            host,
            "check run container",
            &[
                "ps",
                "--all",
                "--filter",
                &format!("name=^{name}$"),
                "--format",
                "{{.Names}}",
            ],
        )
        .map_err(|reason| format!("cannot check whether run container {name} is gone: {reason}"))?;
        if !listed.lines().any(|line| line.trim() == name) {
            return Ok(());
        }
        if attempt < REMOVE_ATTEMPTS {
            thread::sleep(REMOVE_RETRY);
        }
    }
    Err(format!(
        "run container {name} still exists after {REMOVE_ATTEMPTS} removals"
    ))
}

/// Marker file in the daemon state directory, written once a containerized run
/// can start on this machine. Its presence means an earlier daemon may have left
/// units or containers behind that startup must be able to verify.
pub(crate) const PODMAN_USED_MARKER: &str = "podman-runs-used";

/// Record that podman runs may start, so a later start that cannot verify
/// cleanup refuses to proceed. Creates the state directory if needed.
pub(crate) fn record_podman_use(marker: &Path) -> std::result::Result<(), String> {
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(marker)
        .map(|_| ())
        .map_err(|error| format!("cannot record podman use in {}: {error}", marker.display()))
}

/// Directory a credential socket must sit in when podman runs under a transient
/// unit. `PrivateTmp` hides the daemon's `/tmp` from that unit, but not the
/// runtime directory systemd provides as `RUNTIME_DIRECTORY`. `None` when podman
/// shares this namespace, where any path works.
pub(crate) fn shared_socket_dir(host: &HostEnv) -> std::result::Result<Option<PathBuf>, String> {
    if !host.transient_units {
        return Ok(None);
    }
    std::env::var_os("RUNTIME_DIRECTORY")
        .and_then(|value| {
            value
                .to_string_lossy()
                .split(':')
                .find(|part| !part.is_empty())
                .map(PathBuf::from)
        })
        .map(Some)
        .ok_or_else(|| {
            "runs with a transient unit need RUNTIME_DIRECTORY from systemd for the credential socket"
                .to_string()
        })
}

/// Remove what an earlier daemon left behind, on the transient-unit path, whatever
/// the current configuration says: a run begun before a crash can keep running
/// after a restart with runs disabled. Direct runs (macOS) have no unit to verify,
/// and their podman machine may be stopped on purpose, so startup does not
/// reconcile them.
///
/// Without the podman-use marker (`podman_used_before` is false) no run can have
/// left anything behind, so startup does not touch the user manager or podman at
/// all. That keeps a fresh install working whether or not the tools are present
/// or the manager is running. With the marker, a missing tool or a failed check
/// is an error, and the caller refuses to start so the service manager retries.
pub(crate) fn reconcile_leftovers(
    host: &HostEnv,
    podman_used_before: bool,
) -> std::result::Result<(), String> {
    if !host.transient_units || !podman_used_before {
        return Ok(());
    }
    let missing: Vec<&str> = ["systemctl", "systemd-run", "podman"]
        .into_iter()
        .filter(|tool| !on_path(&host.path, tool))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "leftover runs from an earlier barged cannot be verified: not found on PATH: {}",
            missing.join(", ")
        ));
    }

    for unit in run_units(host)? {
        stop_unit(host, &unit);
    }
    ensure_no_run_units_active(host)?;

    let listed = podman_output(
        host,
        "scan for leftover run containers",
        &[
            "ps",
            "--all",
            "--filter",
            &format!("label={OWNER_LABEL}"),
            "--format",
            "{{.Names}}",
        ],
    )?;
    for name in lines_with_prefix(listed.as_bytes(), UNIT_PREFIX) {
        remove_container(host, name)?;
    }

    // A unit registered while the scan ran would show up here.
    ensure_no_run_units_active(host)
}

/// Fail when any barge run unit is still active.
fn ensure_no_run_units_active(host: &HostEnv) -> std::result::Result<(), String> {
    for unit in run_units(host)? {
        if unit_active(host, &unit).map_err(|error| error.to_string())? {
            return Err(format!("leftover run unit {unit} is still active"));
        }
    }
    Ok(())
}

/// Names of barge run units as systemd lists them, active or not.
fn run_units(host: &HostEnv) -> std::result::Result<Vec<String>, String> {
    let output = systemctl(host)
        .args([
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            &format!("{UNIT_PREFIX}*"),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("cannot run systemctl: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl could not list run units: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(lines_with_prefix(&output.stdout, UNIT_PREFIX)
        .into_iter()
        .map(str::to_owned)
        .collect())
}

/// Stdout of one podman control call, which must succeed.
fn podman_output(
    host: &HostEnv,
    description: &str,
    args: &[&str],
) -> std::result::Result<String, String> {
    let output = podman_control(host, description)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("cannot run podman: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "podman {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `systemctl --user` with the same forwarded environment, so the user bus
/// resolves the same way as for `systemd-run`.
fn systemctl(host: &HostEnv) -> Command {
    let mut cmd = Command::new("systemctl");
    cmd.env_clear()
        .envs(forwarded_env(host).iter().map(|(key, value)| (key, value)))
        .arg("--user");
    cmd
}

/// Variables passed to the podman process and its unit: the executor's `HOME`,
/// `PATH` and `USER`, plus the set passthrough variables.
fn forwarded_env(host: &HostEnv) -> Vec<(OsString, OsString)> {
    let mut vars = vec![
        (OsString::from("HOME"), host.home.as_os_str().to_owned()),
        (OsString::from("PATH"), OsString::from(&host.path)),
        (OsString::from("USER"), OsString::from(&host.user)),
    ];
    for key in PODMAN_HOST_PASSTHROUGH_VARS {
        if let Some(value) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            vars.push((OsString::from(key), value));
        }
    }
    vars
}

/// The `systemd-run` argument vector. It sets only what the wrapped podman call
/// needs: no sandboxing, a stop timeout and a description.
fn systemd_run_args(unit: &str, description: &str, vars: &[(OsString, OsString)]) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--user",
        "--quiet",
        "--collect",
        "--wait",
        "--pipe",
        "--property=KillMode=mixed",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.push(OsString::from(format!("--unit={unit}")));
    args.push(OsString::from(format!("--description={description}")));
    args.push(OsString::from(format!(
        "--property=TimeoutStopSec={STOP_TIMEOUT}"
    )));
    for (key, value) in vars {
        let mut setenv = OsString::from("--setenv=");
        setenv.push(key);
        setenv.push("=");
        setenv.push(value);
        args.push(setenv);
    }
    args.push(OsString::from("--"));
    args.push(OsString::from("podman"));
    args
}

/// Whether an executable named `name` exists in `path`.
fn on_path(path: &str, name: &str) -> bool {
    path.split(':')
        .filter(|dir| !dir.is_empty())
        .any(|dir| Path::new(dir).join(name).is_file())
}

/// Non-empty lines of `bytes` whose first field starts with `prefix`, so
/// `systemctl list-units` rows and `podman ps` names parse the same way.
fn lines_with_prefix<'a>(bytes: &'a [u8], prefix: &str) -> Vec<&'a str> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.starts_with(prefix))
        .collect()
}

/// Stand-ins for `systemd-run` and `systemctl`, driven by files in a state
/// directory. A unit's `systemd-run` writes its pid to `units/<unit>.pid` and
/// execs the podman call. `systemctl stop` sends SIGTERM to that pid and waits
/// for it to exit, and `is-active` checks liveness. `register-delay` makes
/// `systemd-run` register late, and `leftover-units` is what `list-units` prints.
#[cfg(test)]
pub(crate) mod fakes {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    const SYSTEMD_RUN: &str = r#"#!/bin/sh
state="__STATE__"
unit=""
for arg in "$@"; do
  case "$arg" in --unit=*) unit="${arg#--unit=}" ;; esac
done
printf 'systemd-run %s\n' "$*" >> "$state/calls.log"
if [ -f "$state/launch-fails" ]; then echo "Failed to connect to bus" >&2; exit 1; fi
if [ -f "$state/register-delay" ]; then sleep 1; fi
while [ "$1" != "--" ]; do
  [ "$#" -gt 0 ] || exit 2
  shift
done
shift
if [ -n "$unit" ]; then echo $$ > "$state/units/$unit.pid"; fi
exec "$@"
"#;

    const SYSTEMCTL: &str = r#"#!/bin/sh
state="__STATE__"
if [ -f "$state/manager-down" ]; then echo "Failed to connect to bus" >&2; exit 1; fi
printf 'systemctl %s\n' "$*" >> "$state/calls.log"
alive() { kill -0 "$1" 2>/dev/null && [ "$(ps -o stat= -p "$1" 2>/dev/null | cut -c1)" != "Z" ]; }
for last; do :; done
case "$2" in
  list-units)
    if [ -f "$state/leftover-units" ]; then cat "$state/leftover-units"; fi
    exit 0
    ;;
  stop)
    pidfile="$state/units/$last.pid"
    if [ -f "$state/ignore-stop" ]; then exit 0; fi
    if [ -f "$pidfile" ]; then
      pid=$(cat "$pidfile")
      kill -TERM "$pid" 2>/dev/null
      i=0
      while alive "$pid" && [ "$i" -lt 400 ]; do
        sleep 0.05
        i=$((i + 1))
      done
    fi
    touch "$state/stopped-after-stop"
    if [ -f "$state/collect-after-stop" ]; then rm -f "$pidfile"; fi
    exit 0
    ;;
  is-active)
    pidfile="$state/units/$last.pid"
    if [ -f "$pidfile" ] && alive "$(cat "$pidfile")"; then exit 0; fi
    if [ -f "$state/active-after-stop" ] && [ -f "$state/stopped-after-stop" ]; then exit 0; fi
    if [ -f "$state/collect-after-stop" ]; then exit 4; fi
    exit 3
    ;;
esac
exit 0
"#;

    /// Write the `systemd-run`, `systemctl` and podman stand-ins into `bin_dir`,
    /// with their state under `state`. Containers listed one per line in
    /// `state/containers` are what `podman ps` reports; `podman rm` removes them
    /// unless `state/stuck` exists, and `state/ps-fails` makes listing fail.
    pub(crate) fn install(bin_dir: &Path, state: &Path) {
        fs::create_dir_all(state.join("units")).expect("units dir");
        write(bin_dir, "systemd-run", SYSTEMD_RUN, state);
        write(bin_dir, "systemctl", SYSTEMCTL, state);
        write(bin_dir, "podman", PODMAN, state);
    }

    const PODMAN: &str = r#"#!/bin/sh
state="__STATE__"
containers="$state/containers"
if [ -f "$state/podman-down" ]; then echo "podman: unavailable" >&2; exit 125; fi
printf 'podman %s\n' "$*" >> "$state/calls.log"
case "$1" in
  ps)
    if [ -f "$state/ps-fails" ]; then exit 1; fi
    case "$*" in
      *name=*)
        name=$(echo "$*" | sed 's/.*name=\^\(.*\)\$ .*/\1/')
        if [ -f "$containers" ] && grep -qx "$name" "$containers"; then echo "$name"; fi
        ;;
      *)
        if [ -f "$containers" ]; then cat "$containers"; fi
        ;;
    esac
    exit 0
    ;;
  rm)
    for name; do :; done
    if [ -f "$state/stuck" ]; then exit 0; fi
    if [ -f "$containers" ]; then
      grep -vx "$name" "$containers" > "$containers.tmp"
      mv "$containers.tmp" "$containers"
    fi
    exit 0
    ;;
esac
exit 0
"#;

    fn write(dir: &Path, name: &str, template: &str, state: &Path) {
        let path = dir.join(name);
        let body = template.replace("__STATE__", &state.display().to_string());
        fs::write(&path, body).expect("write fake");
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vars() -> Vec<(OsString, OsString)> {
        vec![
            (OsString::from("HOME"), OsString::from("/home/barge")),
            (
                OsString::from("PATH"),
                OsString::from("/home/barge/.cargo/bin:/usr/bin"),
            ),
            (OsString::from("USER"), OsString::from("barge")),
        ]
    }

    #[test]
    fn systemd_run_argv_names_the_unit_and_adds_no_sandboxing() {
        let args: Vec<String> = systemd_run_args(
            "barge-run-cmd-run_42",
            "barge run barge-run-cmd-run_42",
            &sample_vars(),
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

        for expected in [
            "--user",
            "--quiet",
            "--collect",
            "--wait",
            "--pipe",
            "--unit=barge-run-cmd-run_42",
            "--description=barge run barge-run-cmd-run_42",
            "--property=KillMode=mixed",
            "--property=TimeoutStopSec=15s",
            "--setenv=PATH=/home/barge/.cargo/bin:/usr/bin",
        ] {
            assert!(
                args.iter().any(|arg| arg == expected),
                "missing {expected}: {args:?}"
            );
        }
        let separator = args.iter().position(|arg| arg == "--").expect("separator");
        assert_eq!(args.get(separator + 1).map(String::as_str), Some("podman"));
        assert!(
            args.iter().all(|arg| !arg.contains("Protect")
                && !arg.contains("Private")
                && !arg.contains("NoNewPrivileges")
                && !arg.contains("RestrictNamespaces")
                && !arg.contains("SystemCallFilter")),
            "the podman unit must carry no sandboxing: {args:?}"
        );
    }

    #[test]
    fn lines_with_prefix_keeps_only_first_fields_that_match() {
        let listed = b"barge-run-cmd-a.service loaded active running Old\n\
            other.service loaded active running Not ours\n\
            \n\
            barge-run-tc-b.service loaded failed failed Also ours\n";
        assert_eq!(
            lines_with_prefix(listed, UNIT_PREFIX),
            vec!["barge-run-cmd-a.service", "barge-run-tc-b.service"]
        );
        assert!(lines_with_prefix(&[0xff, 0xfe], UNIT_PREFIX).is_empty());
    }

    #[test]
    fn control_units_are_named_per_process_and_sequence() {
        let host = HostEnv {
            home: "/home/barge".into(),
            path: "/usr/bin".to_string(),
            user: "barge".to_string(),
            transient_units: true,
        };
        let unit_arg = |cmd: &Command| {
            cmd.get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .find(|arg| arg.starts_with("--unit="))
                .expect("unit argument")
        };
        let first = unit_arg(&podman_control(&host, "one"));
        let second = unit_arg(&podman_control(&host, "two"));
        assert!(
            first.starts_with(&format!("--unit={UNIT_PREFIX}ctl-{}-", std::process::id())),
            "{first}"
        );
        assert_ne!(first, second);
    }

    /// A host whose `systemd-run`, `systemctl` and podman are the stand-ins.
    #[cfg(unix)]
    fn fake_host(temp: &barge::testing::TempDir) -> (HostEnv, std::path::PathBuf) {
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        std::fs::create_dir_all(&state).expect("state dir");
        fakes::install(&bin_dir, &state);
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".to_string(),
            transient_units: true,
        };
        (host, state)
    }

    #[cfg(unix)]
    #[test]
    fn unit_active_distinguishes_a_collected_unit_from_a_query_failure() {
        let temp = barge::testing::TempDir::new("barged-collected-unit").expect("temp dir");
        let (host, state) = fake_host(&temp);
        let unit = "barge-run-cmd-collected.service";
        std::fs::write(state.join("collect-after-stop"), "").expect("collect marker");

        stop_unit(&host, unit);

        assert_eq!(
            unit_active(&host, unit),
            Err(UnitActiveError::Missing {
                unit: unit.to_string()
            })
        );

        std::fs::write(state.join("manager-down"), "").expect("manager-down marker");
        assert!(matches!(
            unit_active(&host, unit),
            Err(UnitActiveError::CouldNotReport(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_stops_run_units_and_removes_only_labelled_run_containers() {
        let temp = barge::testing::TempDir::new("barged-reconcile").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(
            state.join("leftover-units"),
            "barge-run-cmd-old.service loaded active running stale\n\
             unrelated.service loaded active running not ours\n",
        )
        .expect("units");
        std::fs::write(state.join("containers"), "barge-run-tc-old\n").expect("containers");

        reconcile_leftovers(&host, true).expect("reconcile succeeds");

        let calls = std::fs::read_to_string(state.join("calls.log")).expect("calls");
        assert!(
            calls.contains("systemctl --user stop barge-run-cmd-old.service"),
            "stale run unit must be stopped: {calls}"
        );
        assert!(!calls.contains("unrelated.service"), "{calls}");
        assert!(
            calls.contains("podman rm --force barge-run-tc-old"),
            "{calls}"
        );
        assert!(
            calls.contains(&format!("label={OWNER_LABEL}")),
            "scan filters by owner label: {calls}"
        );
        assert!(
            !state.join("containers").exists()
                || !std::fs::read_to_string(state.join("containers"))
                    .unwrap()
                    .contains("barge-run-tc-old"),
            "the removed container must be gone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_fails_when_the_container_scan_fails() {
        let temp = barge::testing::TempDir::new("barged-reconcile-scan").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("ps-fails"), "").expect("marker");

        let error =
            reconcile_leftovers(&host, true).expect_err("a failed scan must refuse startup");
        assert!(error.contains("podman ps failed"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_fails_when_a_removed_container_is_still_present() {
        let temp = barge::testing::TempDir::new("barged-reconcile-stuck").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("containers"), "barge-run-cmd-old\n").expect("names");
        std::fs::write(state.join("stuck"), "").expect("marker");

        let error = reconcile_leftovers(&host, true).expect_err("a surviving container must fail");
        assert!(error.contains("still exists"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_launcher_is_never_read_as_an_absent_container() {
        // `systemd-run` exits 1 without starting podman, as after a bus failure
        // or a unit-name collision. The container is still there.
        let temp = barge::testing::TempDir::new("barged-launcher-fails").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("containers"), "barge-run-cmd-surviving\n").expect("names");
        std::fs::write(state.join("launch-fails"), "").expect("marker");

        let removal = remove_container(&host, "barge-run-cmd-surviving")
            .expect_err("a launcher failure must not report the container gone");
        assert!(removal.contains("cannot check"), "{removal}");

        let reconcile = reconcile_leftovers(&host, true)
            .expect_err("startup must refuse when the leftover cannot be verified");
        assert!(
            reconcile.contains("podman ps failed") || reconcile.contains("Failed"),
            "{reconcile}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_fails_when_a_stopped_unit_is_still_active() {
        let temp = barge::testing::TempDir::new("barged-reconcile-active").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(
            state.join("leftover-units"),
            "barge-run-cmd-old.service loaded active running stale\n",
        )
        .expect("units");
        // The stop is ignored and the unit's pid is this test process, which is
        // alive, so the unit is still active after the stop.
        std::fs::write(state.join("ignore-stop"), "").expect("marker");
        std::fs::write(
            state.join("units/barge-run-cmd-old.service.pid"),
            format!("{}\n", std::process::id()),
        )
        .expect("pid");

        let error = reconcile_leftovers(&host, true).expect_err("an active unit must fail");
        assert!(error.contains("still active"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_tool_with_a_surviving_leftover_fails_closed() {
        // podman ran here before, and podman has since left PATH.
        let temp = barge::testing::TempDir::new("barged-missing-tool").expect("temp dir");
        let bin_dir = temp.child("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: bin_dir.display().to_string(),
            user: "tester".to_string(),
            transient_units: true,
        };
        let error = reconcile_leftovers(&host, true).expect_err("a prior run must be verifiable");
        assert!(error.contains("not found on PATH"), "{error}");
        assert!(error.contains("podman"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_tool_on_an_install_that_never_ran_podman_starts_normally() {
        let temp = barge::testing::TempDir::new("barged-never-ran").expect("temp dir");
        let bin_dir = temp.child("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: bin_dir.display().to_string(),
            user: "tester".to_string(),
            transient_units: true,
        };
        reconcile_leftovers(&host, false).expect("nothing of ours can have started");
    }

    #[test]
    fn direct_runs_are_not_reconciled_at_startup() {
        let host = HostEnv {
            home: "/home/barge".into(),
            path: "/nonexistent".to_string(),
            user: "barge".to_string(),
            transient_units: false,
        };
        reconcile_leftovers(&host, true).expect("direct runs skip the startup reconciliation");
    }

    #[test]
    fn the_podman_use_marker_is_created_once_and_keeps_its_directory() {
        let temp = barge::testing::TempDir::new("barged-marker").expect("temp dir");
        let marker = temp.child("state").join(PODMAN_USED_MARKER);
        record_podman_use(&marker).expect("first record");
        record_podman_use(&marker).expect("repeated record");
        assert!(marker.is_file(), "the marker must exist once recorded");
    }

    #[cfg(unix)]
    #[test]
    fn fresh_install_with_tools_but_no_manager_or_podman_never_touches_them() {
        // Installed tools whose user manager and podman are unavailable: an
        // install that never ran podman must start without calling either.
        let temp = barge::testing::TempDir::new("barged-fresh-install").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("manager-down"), "").expect("manager marker");
        std::fs::write(state.join("podman-down"), "").expect("podman marker");

        reconcile_leftovers(&host, false).expect("a fresh install starts without verification");

        assert!(
            !state.join("calls.log").exists(),
            "startup must not call the user manager or podman on a fresh install"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prior_podman_use_with_a_dead_user_manager_fails_closed() {
        let temp = barge::testing::TempDir::new("barged-dead-manager").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("manager-down"), "").expect("manager marker");

        let error = reconcile_leftovers(&host, true).expect_err("cleanup must be verifiable");
        assert!(
            error.contains("systemctl could not list run units"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn prior_podman_use_with_an_unavailable_podman_fails_closed() {
        let temp = barge::testing::TempDir::new("barged-dead-podman").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("podman-down"), "").expect("podman marker");

        let error = reconcile_leftovers(&host, true).expect_err("cleanup must be verifiable");
        assert!(error.contains("podman ps failed"), "{error}");
    }
}
