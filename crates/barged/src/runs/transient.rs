//! Podman calls as transient systemd user units.
//!
//! `barged`'s own unit sandboxes the daemon (no new privileges, private
//! namespaces, read-only home). Rootless podman cannot map its uid range from
//! inside that sandbox, so on Linux every podman call starts a transient unit
//! in the user manager instead. The unit runs outside `barged`'s namespaces
//! and carries no sandbox properties of its own. `--pipe` relays stdio and
//! `--wait` returns the unit's exit status.
//!
//! Units are named with the `barge-run-` prefix. A run's unit shares its
//! container's name (`barge-run-cmd-<id>` or `barge-run-tc-<id>`), so cancel
//! targets one name. Short control calls get `barge-run-ctl-<n>`. Startup
//! cleanup removes leftovers of either kind, plus containers that carry
//! [`OWNER_LABEL`].
//!
//! Off Linux (macOS launchd guests) there is no user manager, so podman runs
//! directly, as it did before.

use std::ffi::OsString;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use super::exec::HostEnv;

/// Prefix of every transient unit and container barged creates for runs.
pub(crate) const UNIT_PREFIX: &str = "barge-run-";

/// Label on every run container, so startup cleanup never touches containers
/// barged did not start.
pub(crate) const OWNER_LABEL: &str = "io.barge.owner=barged";

/// How long systemd waits for a unit to stop before it kills the rest of it.
const STOP_TIMEOUT: &str = "15s";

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
/// podman arguments. On Linux this is `systemd-run --user … -- podman …`.
pub(crate) fn podman(host: &HostEnv, unit: &str, description: &str) -> Command {
    let vars = forwarded_env(host);
    if cfg!(target_os = "linux") {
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

/// Command for a short podman control call under a fresh `barge-run-ctl-<n>`
/// unit.
pub(crate) fn podman_control(host: &HostEnv, description: &str) -> Command {
    let seq = CONTROL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    podman(host, &format!("{UNIT_PREFIX}ctl-{seq}"), description)
}

/// Run `podman args…` as a control call with no output, and report success.
pub(crate) fn podman_quiet(host: &HostEnv, description: &str, args: &[&str]) -> bool {
    podman_control(host, description)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Ask the user manager to stop `unit`. Returns without waiting, since the
/// caller is the run loop and a stop job completes on its own. A unit that is
/// already gone is not an error.
pub(crate) fn stop_unit(host: &HostEnv, unit: &str) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let _ = systemctl(host)
        .args(["stop", "--no-block", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Remove run units and labelled containers left by a `barged` that crashed.
/// It runs at startup, before any run starts, so every match is stale.
/// Failures are ignored: startup proceeds and the image check reports any
/// real problem.
pub(crate) fn clean_leftovers(host: &HostEnv) {
    if cfg!(target_os = "linux") {
        let listed = systemctl(host)
            .args([
                "list-units",
                "--all",
                "--plain",
                "--no-legend",
                &format!("{UNIT_PREFIX}*"),
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(output) = listed {
            for unit in lines_with_prefix(&output.stdout, UNIT_PREFIX) {
                stop_unit(host, unit);
            }
        }
    }

    let listed = podman_control(host, "scan for leftover run containers")
        .args([
            "ps",
            "--all",
            "--filter",
            &format!("label={OWNER_LABEL}"),
            "--format",
            "{{.Names}}",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(output) = listed {
        for name in lines_with_prefix(&output.stdout, UNIT_PREFIX) {
            podman_quiet(
                host,
                "remove leftover run container",
                &["rm", "--force", name],
            );
        }
    }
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

/// Variables passed to the podman process and its unit: the executor's
/// `HOME`, `PATH` and `USER`, plus the set passthrough variables.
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

/// The `systemd-run` argument vector. It sets only what the wrapped podman
/// call needs: no sandboxing, a stop timeout and a description.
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

/// Non-empty lines of `bytes` that start with `prefix`, first field only, so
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
    fn control_units_get_distinct_names() {
        let host = HostEnv {
            home: "/home/barge".into(),
            path: "/usr/bin".to_string(),
            user: "barge".to_string(),
        };
        let first = podman_control(&host, "one");
        let second = podman_control(&host, "two");
        let unit_arg = |cmd: &Command| {
            cmd.get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .find(|arg| arg.starts_with("--unit="))
        };
        if cfg!(target_os = "linux") {
            let first = unit_arg(&first).expect("first unit");
            let second = unit_arg(&second).expect("second unit");
            assert!(first.starts_with("--unit=barge-run-ctl-"), "{first}");
            assert_ne!(first, second);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_cleanup_stops_only_run_units_and_removes_labelled_run_containers() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp = barge::testing::TempDir::new("barged-transient-cleanup").expect("temp dir");
        let bin_dir = temp.child("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let log = temp.child("calls.log");
        let write = |name: &str, body: &str| {
            let path = bin_dir.join(name);
            fs::write(&path, body).expect("write fake");
            let mut perms = fs::metadata(&path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).expect("chmod");
        };
        // Pass-through `systemd-run`: drop options up to `--`, then exec the rest.
        write(
            "systemd-run",
            &format!(
                "#!/bin/sh\nprintf 'systemd-run %s\\n' \"$*\" >> \"{log}\"\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nexec \"$@\"\n",
                log = log.display()
            ),
        );
        write(
            "systemctl",
            &format!(
                "#!/bin/sh\nprintf 'systemctl %s\\n' \"$*\" >> \"{log}\"\ncase \"$*\" in\n  *list-units*) echo 'barge-run-cmd-old.service loaded active running stale'; echo 'unrelated.service loaded active running x' ;;\nesac\nexit 0\n",
                log = log.display()
            ),
        );
        write(
            "podman",
            &format!(
                "#!/bin/sh\nprintf 'podman %s\\n' \"$*\" >> \"{log}\"\ncase \"$1\" in\n  ps) printf 'barge-run-tc-old\\nkeep-me\\n' ;;\nesac\nexit 0\n",
                log = log.display()
            ),
        );
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".to_string(),
        };

        clean_leftovers(&host);

        let calls = fs::read_to_string(&log).expect("read calls");
        assert!(
            calls.contains("systemctl --user stop --no-block barge-run-cmd-old.service"),
            "stale run unit must be stopped: {calls}"
        );
        assert!(
            !calls.contains("unrelated.service"),
            "only barge-run- units may be stopped: {calls}"
        );
        assert!(
            calls.contains("podman rm --force barge-run-tc-old"),
            "labelled leftover container must be removed: {calls}"
        );
        assert!(
            !calls.contains("rm --force keep-me"),
            "containers without the barge prefix must be kept: {calls}"
        );
        assert!(
            calls.contains(&format!("label={OWNER_LABEL}")),
            "scan must filter by owner label: {calls}"
        );
    }
}
