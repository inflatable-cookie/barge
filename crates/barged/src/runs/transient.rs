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
use std::path::Path;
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

/// Whether `unit` is active. An error means systemctl could not say.
pub(crate) fn unit_active(host: &HostEnv, unit: &str) -> std::result::Result<bool, String> {
    if !host.transient_units {
        return Ok(false);
    }
    let status = systemctl(host)
        .args(["is-active", "--quiet", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("cannot run systemctl: {error}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(3) => Ok(false),
        other => Err(format!("systemctl could not report on {unit}: {other:?}")),
    }
}

/// Remove container `name` and confirm it is gone. Fails when it remains, or when
/// podman cannot say.
pub(crate) fn remove_container(host: &HostEnv, name: &str) -> std::result::Result<(), String> {
    for attempt in 1..=REMOVE_ATTEMPTS {
        // A failed removal is judged by the existence check, not by its exit code.
        let _ = podman_exit(host, "remove run container", &["rm", "--force", name]);
        match podman_exit(host, "check run container", &["container", "exists", name]) {
            // `podman container exists` exits 1 when the container is absent.
            Some(1) => return Ok(()),
            Some(0) => {
                if attempt < REMOVE_ATTEMPTS {
                    thread::sleep(REMOVE_RETRY);
                }
            }
            other => {
                return Err(format!(
                    "cannot check whether run container {name} is gone: {other:?}"
                ))
            }
        }
    }
    Err(format!(
        "run container {name} still exists after {REMOVE_ATTEMPTS} removals"
    ))
}

/// Remove what an earlier daemon left behind. It runs at every start on the
/// transient-unit path, whatever the current configuration says, because a run
/// begun before a crash can keep running after a restart with runs disabled.
/// Direct runs (macOS) have no unit to verify, and their podman machine may be
/// stopped on purpose, so startup does not reconcile them. A missing tool means
/// nothing of that kind can be running, so that part is skipped. Any other
/// failure is an error, and the caller refuses to start so the service manager
/// retries.
pub(crate) fn reconcile_leftovers(host: &HostEnv) -> std::result::Result<(), String> {
    if !host.transient_units {
        return Ok(());
    }
    let units = on_path(&host.path, "systemctl");
    if units {
        for unit in run_units(host)? {
            stop_unit(host, &unit);
        }
        ensure_no_run_units_active(host)?;
    }

    let containers = on_path(&host.path, "podman") && on_path(&host.path, "systemd-run");
    if containers {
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
    }

    if units {
        // A unit registered while the scan ran would show up here.
        ensure_no_run_units_active(host)?;
    }
    Ok(())
}

/// Fail when any barge run unit is still active.
fn ensure_no_run_units_active(host: &HostEnv) -> std::result::Result<(), String> {
    for unit in run_units(host)? {
        if unit_active(host, &unit)? {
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
    exit 0
    ;;
  is-active)
    pidfile="$state/units/$last.pid"
    if [ -f "$pidfile" ] && alive "$(cat "$pidfile")"; then exit 0; fi
    exit 3
    ;;
esac
exit 0
"#;

    /// Write the `systemd-run` and `systemctl` stand-ins into `bin_dir`, with
    /// their state under `state`.
    pub(crate) fn install(bin_dir: &Path, state: &Path) {
        fs::create_dir_all(state.join("units")).expect("units dir");
        write(bin_dir, "systemd-run", SYSTEMD_RUN, state);
        write(bin_dir, "systemctl", SYSTEMCTL, state);
    }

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

    #[cfg(unix)]
    fn fake_host(temp: &barge::testing::TempDir) -> (HostEnv, std::path::PathBuf) {
        let bin_dir = temp.child("bin");
        let state = temp.child("state");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        std::fs::create_dir_all(&state).expect("state dir");
        fakes::install(&bin_dir, &state);
        let path = bin_dir.join("podman");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf 'podman %s\\n' \"$*\" >> \"{log}\"\n\
                 case \"$1\" in\n\
                 ps) if [ -f \"{state}/ps-fails\" ]; then exit 1; fi; cat \"{state}/leftover-containers\" 2>/dev/null; exit 0 ;;\n\
                 rm) exit 0 ;;\n\
                 container) if [ -f \"{state}/stuck\" ]; then exit 0; fi; exit 1 ;;\n\
                 esac\nexit 1\n",
                log = state.join("calls.log").display(),
                state = state.display(),
            ),
        )
        .expect("write podman");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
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
    fn reconcile_stops_run_units_and_removes_only_labelled_run_containers() {
        let temp = barge::testing::TempDir::new("barged-reconcile").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(
            state.join("leftover-units"),
            "barge-run-cmd-old.service loaded active running stale\n\
             unrelated.service loaded active running not ours\n",
        )
        .expect("units");
        std::fs::write(
            state.join("leftover-containers"),
            "barge-run-tc-old\nkeep-me\n",
        )
        .expect("containers");

        reconcile_leftovers(&host).expect("reconcile succeeds");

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
        assert!(!calls.contains("keep-me"), "{calls}");
        assert!(
            calls.contains(&format!("label={OWNER_LABEL}")),
            "scan filters by owner label: {calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_fails_when_the_container_scan_fails() {
        let temp = barge::testing::TempDir::new("barged-reconcile-scan").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("ps-fails"), "").expect("marker");

        let error = reconcile_leftovers(&host).expect_err("a failed scan must refuse startup");
        assert!(error.contains("podman ps failed"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_fails_when_a_removed_container_is_still_present() {
        let temp = barge::testing::TempDir::new("barged-reconcile-stuck").expect("temp dir");
        let (host, state) = fake_host(&temp);
        std::fs::write(state.join("leftover-containers"), "barge-run-cmd-old\n").expect("names");
        std::fs::write(state.join("stuck"), "").expect("marker");

        let error = reconcile_leftovers(&host).expect_err("a surviving container must fail");
        assert!(error.contains("still exists"), "{error}");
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

        let error = reconcile_leftovers(&host).expect_err("an active unit must fail");
        assert!(error.contains("still active"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_skips_podman_when_it_is_not_installed() {
        let temp = barge::testing::TempDir::new("barged-reconcile-none").expect("temp dir");
        let bin_dir = temp.child("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: bin_dir.display().to_string(),
            user: "tester".to_string(),
            transient_units: true,
        };
        reconcile_leftovers(&host).expect("nothing of ours can be running without podman");
    }
}
