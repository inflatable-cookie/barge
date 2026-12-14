//! Unwired Linux native-run transient unit launcher. Lifecycle management and
//! enabling this boundary belong to the later integration slice.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use barge_containers::Invocation;

use super::exec::{stage_helper_env, HostEnv, EXEC_WAIT_SUBCOMMAND};
use super::private::PrivatePaths;

/// Prepare a user unit; the caller owns the helper and status file and must
/// stop and verify the unit on cancellation before integrating this launcher.
/// `registry_dir` must be the effective Barge registry directory: resolve
/// BARGE_STATE_DIR, then XDG_STATE_HOME/barge, then HOME/.local/state/barge,
/// as Registry::discover does for the daemon account.
#[allow(dead_code)] // Slice 1 is deliberately unwired.
#[allow(clippy::too_many_arguments)]
pub(super) fn invocation(
    host: &HostEnv,
    runtime_dir: &Path,
    registry_dir: &Path,
    private: &PrivatePaths,
    unit: &str,
    work_dir: &Path,
    helper: &Path,
    status: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> io::Result<Invocation> {
    if argv.is_empty() || env.is_empty() || !runtime_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native unit needs a command, environment and absolute runtime directory",
        ));
    }
    let input = stage_helper_env(env)?;
    let mut cmd = Command::new("systemd-run");
    cmd.env_clear()
        .env("HOME", &host.home)
        .env("PATH", &host.path)
        .env("USER", &host.user)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--wait",
            "--pipe",
            "--no-ask-password",
        ])
        .arg(format!("--unit={unit}"));
    if let Some(bus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").filter(|v| !v.is_empty()) {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", bus);
    }
    let bus = runtime_dir.join("bus");
    let manager = runtime_dir.join("systemd");
    for path in
        private
            .paths()
            .map(|p| p.as_path())
            .chain([registry_dir, bus.as_path(), manager.as_path()])
    {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private path must be absolute",
            ));
        }
        cmd.arg(property("InaccessiblePaths", path, true));
    }
    if !work_dir.is_absolute() || !helper.is_absolute() || !status.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native unit paths must be absolute",
        ));
    }
    cmd.arg(raw_property("WorkingDirectory", work_dir))
        .arg("--")
        .arg(systemd_argument(helper.as_os_str()))
        .arg(EXEC_WAIT_SUBCOMMAND)
        .arg(systemd_argument(status.as_os_str()))
        .args(["--read-env", "--"])
        .args(argv.iter().map(|arg| systemd_argument(OsStr::new(arg))));
    Ok(Invocation::new(cmd, "native transient unit", timeout).with_input(Some(input)))
}

// List properties use systemd-run's quoted word parser; string properties
// are passed over D-Bus verbatim and must not be quoted or specifier-escaped.
fn property(name: &str, path: &Path, optional: bool) -> OsString {
    let mut value = format!("--property={name}=\"").into_bytes();
    if optional {
        value.push(b'-');
    }
    for &byte in path.as_os_str().as_bytes() {
        if byte == b'\\' || byte == b'"' {
            value.push(b'\\');
        }
        value.push(byte);
    }
    value.push(b'"');
    OsString::from_vec(value)
}

fn raw_property(name: &str, path: &Path) -> OsString {
    let mut value = OsString::from(format!("--property={name}="));
    value.push(path);
    value
}

// systemd expands dollar expressions in command arguments, including paths.
fn systemd_argument(arg: &OsStr) -> OsString {
    let mut result = Vec::new();
    for &byte in arg.as_bytes() {
        result.push(byte);
        if byte == b'$' {
            result.push(byte);
        }
    }
    OsString::from_vec(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn launches_with_exact_properties_and_private_framed_environment() {
        let temp = barge::testing::TempDir::new("native-unit").unwrap();
        let bin = temp.folder("bin").unwrap();
        let log = temp.child("args");
        let input = temp.child("input");
        let fake = bin.join("systemd-run");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat > '{}'\n",
                log.display(),
                input.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let host = HostEnv {
            home: temp.child("home"),
            path: format!("{}:/usr/bin:/bin", bin.display()),
            user: "tester".into(),
            transient_units: true,
        };
        let private = PrivatePaths::new(
            vec![temp.child("state dir"), temp.child("config")],
            vec![temp.child("key"), temp.child("control.sock")],
        );
        let runtime = temp.child("runtime");
        let work = temp.child("work %dir");
        // An operator-selected BARGE_STATE_DIR can be outside the default.
        let registry = temp.child("custom registry");
        let helper = temp.child("helper");
        let status = temp.child("status");
        let env = BTreeMap::from([("SECRET".into(), "secret value\nsecond line".into())]);
        let argv = vec!["/bin/echo".into(), "$HOME".into()];
        let launch = invocation(
            &host,
            &runtime,
            &registry,
            &private,
            "barge-run-cmd-1",
            &work,
            &helper,
            &status,
            &argv,
            &env,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(launch.output().unwrap().status.success());
        let args = fs::read_to_string(log).unwrap();
        let expected = vec![
            "--user".into(),
            "--quiet".into(),
            "--collect".into(),
            "--wait".into(),
            "--pipe".into(),
            "--no-ask-password".into(),
            "--unit=barge-run-cmd-1".into(),
            property("InaccessiblePaths", &temp.child("state dir"), true)
                .into_string()
                .unwrap(),
            property("InaccessiblePaths", &temp.child("config"), true)
                .into_string()
                .unwrap(),
            property("InaccessiblePaths", &temp.child("key"), true)
                .into_string()
                .unwrap(),
            property("InaccessiblePaths", &temp.child("control.sock"), true)
                .into_string()
                .unwrap(),
            format!("--property=InaccessiblePaths=\"-{}\"", registry.display()),
            property("InaccessiblePaths", &runtime.join("bus"), true)
                .into_string()
                .unwrap(),
            property("InaccessiblePaths", &runtime.join("systemd"), true)
                .into_string()
                .unwrap(),
            format!("--property=WorkingDirectory={}", work.display()),
            "--".into(),
            helper.display().to_string(),
            "__exec-wait".into(),
            status.display().to_string(),
            "--read-env".into(),
            "--".into(),
            "/bin/echo".into(),
            "$$HOME".into(),
        ];
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert!(!args.contains("secret value"));
        let frame = fs::read(input).unwrap();
        assert_eq!(
            u64::from_le_bytes(frame[..8].try_into().unwrap()) as usize,
            frame.len() - 8
        );
        assert_eq!(&frame[8..], b"SECRET=secret value\nsecond line\0");
        assert_eq!(
            property("InaccessiblePaths", Path::new("/a b%\"\\c"), true),
            "--property=InaccessiblePaths=\"-/a b%\\\"\\\\c\""
        );
    }
    #[test]
    fn refuses_empty_inputs_and_relative_paths() {
        let temp = barge::testing::TempDir::new("native-unit-invalid").unwrap();
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: "/usr/bin:/bin".into(),
            user: "tester".into(),
            transient_units: true,
        };
        let absolute = temp.path();
        let relative = Path::new("relative");
        let valid_private = PrivatePaths::default();
        let invalid_private = PrivatePaths::new(vec![relative.into()], vec![]);
        let valid_args = vec!["/bin/true".into()];
        let valid_env = BTreeMap::from([("KEY".into(), "value".into())]);
        let empty_args = Vec::new();
        let empty_env = BTreeMap::new();
        let cases = [
            (
                absolute,
                absolute,
                &valid_private,
                absolute,
                absolute,
                absolute,
                &empty_args,
                &valid_env,
            ),
            (
                absolute,
                absolute,
                &valid_private,
                absolute,
                absolute,
                absolute,
                &valid_args,
                &empty_env,
            ),
            (
                relative,
                absolute,
                &valid_private,
                absolute,
                absolute,
                absolute,
                &valid_args,
                &valid_env,
            ),
            (
                absolute,
                relative,
                &valid_private,
                absolute,
                absolute,
                absolute,
                &valid_args,
                &valid_env,
            ),
            (
                absolute,
                absolute,
                &invalid_private,
                absolute,
                absolute,
                absolute,
                &valid_args,
                &valid_env,
            ),
            (
                absolute,
                absolute,
                &valid_private,
                relative,
                absolute,
                absolute,
                &valid_args,
                &valid_env,
            ),
            (
                absolute,
                absolute,
                &valid_private,
                absolute,
                relative,
                absolute,
                &valid_args,
                &valid_env,
            ),
            (
                absolute,
                absolute,
                &valid_private,
                absolute,
                absolute,
                relative,
                &valid_args,
                &valid_env,
            ),
        ];
        for (runtime, registry, private, work, helper, status, args, env) in cases {
            let error = invocation(
                &host,
                runtime,
                registry,
                private,
                "test",
                work,
                helper,
                status,
                args,
                env,
                Duration::from_secs(5),
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[cfg(has_static_exec_helper)]
    #[test]
    fn helper_receives_environment_and_records_child_exit() {
        let temp = barge::testing::TempDir::new("native-unit-status").unwrap();
        let bin = temp.folder("bin").unwrap();
        let fake = bin.join("systemd-run");
        fs::write(
            &fake,
            "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let helper = temp.child("helper");
        fs::write(
            &helper,
            include_bytes!(concat!(env!("OUT_DIR"), "/barged-exec-static")),
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin.display()),
            user: "tester".into(),
            transient_units: true,
        };
        let status = temp.child("status");
        let env = BTreeMap::from([("SECRET".into(), "private value".into())]);
        let args = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printenv SECRET; exit 23".into(),
        ];
        let output = invocation(
            &host,
            &temp.child("runtime"),
            &temp.child("registry"),
            &PrivatePaths::default(),
            "barge-run-cmd-status",
            temp.path(),
            &helper,
            &status,
            &args,
            &env,
            Duration::from_secs(5),
        )
        .unwrap()
        .output()
        .unwrap();
        assert_eq!(output.stdout, b"private value\n");
        assert_eq!(fs::read_to_string(status).unwrap().trim(), "exit 23");
    }
}
