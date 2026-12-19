//! Native-run isolation on Linux (`runs.isolation: "unit"`): each native command
//! runs as a systemd user transient unit that hides barged's authority.
//!
//! The unit's `InaccessiblePaths=` hide barged's state, config, control socket
//! and key, the barge registry directory, and the user-manager sockets
//! (`$XDG_RUNTIME_DIR/bus` and `$XDG_RUNTIME_DIR/systemd`). Without the sockets a
//! run could start a sibling unit that sees none of that. The command's
//! environment crosses on stdin and its exit status comes back through the
//! status file, as in container runs. Units are named with the `barge-run-`
//! prefix so startup reconciliation finds leftovers. The exec helper also
//! applies the Landlock layer (`runs::landlock`) to the workload child, and
//! the probe refuses below Landlock ABI 9.

use std::collections::hash_map::RandomState;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use barge_containers::Invocation;

use super::exec::{stage_helper_env, HostEnv, EXEC_WAIT_SUBCOMMAND};
use super::landlock;
use super::private::PrivatePaths;
use super::transient::UNIT_PREFIX;

/// Exit status of the probe's command when its hidden sentinel is still visible.
const PROBE_VISIBLE: i32 = 42;
/// Exit status of the probe's command when its read-only sentinel is still writable.
const PROBE_WRITABLE: i32 = 43;
/// The probe's command: `$1` is the hidden sentinel directory, `$2` the
/// read-only one. The write check must not use `:`: it is a POSIX special
/// built-in, and a failed redirection on one ends a POSIX shell, so under
/// `bash --posix` the old `:`-form exited 1 exactly when the folder was
/// correctly read-only. `true` is an ordinary command, so the failure is
/// just a nonzero status; `2>/dev/null` comes first to suppress it.
const PROBE_SCRIPT: &str = r#"if [ -s "$1/secret" ]; then exit 42; fi; if true 2>/dev/null > "$2/probe"; then exit 43; fi; exit 0"#;
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Distinct names tried for the probe directory before the probe gives up.
const PROBE_NAME_ATTEMPTS: u32 = 8;

/// Counter making transient unit names unique within this process, so
/// parallel tests never collide on `barge-run-prereq-<pid>`-style names.
static UNIT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn unique_unit(prefix: &str) -> String {
    let n = UNIT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}{}-{}", std::process::id(), n)
}

/// The barge registry directory a native run must not see. Resolved as the
/// `barge` CLI does: `BARGE_STATE_DIR`, then `XDG_STATE_HOME/barge`, then
/// `~/.local/state/barge`.
pub(super) fn registry_dir() -> Result<PathBuf, String> {
    registry_dir_from(|name| std::env::var_os(name))
}

fn registry_dir_from(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    let dir = if let Some(dir) = set("BARGE_STATE_DIR") {
        PathBuf::from(dir)
    } else if let Some(state) = set("XDG_STATE_HOME") {
        PathBuf::from(state).join("barge")
    } else if let Some(home) = set("HOME") {
        PathBuf::from(home).join(".local/state/barge")
    } else {
        return Err("cannot locate the barge registry: set BARGE_STATE_DIR or HOME".to_string());
    };
    if dir.is_absolute() {
        Ok(dir)
    } else {
        Err(format!(
            "barge registry directory {} must be absolute",
            dir.display()
        ))
    }
}

/// The user manager's runtime directory, which the transient units need to
/// reach the manager.
pub(super) fn runtime_dir() -> Result<PathBuf, String> {
    runtime_dir_from(|name| std::env::var_os(name))
}

fn runtime_dir_from(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf, String> {
    match var("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        Some(dir) if Path::new(&dir).is_absolute() => Ok(PathBuf::from(dir)),
        _ => Err("runs.isolation \"unit\" needs XDG_RUNTIME_DIR, an absolute path set by the user manager".to_string()),
    }
}

/// Paths a native unit must not see: barged's private paths, the registry
/// directory, and the user-manager sockets.
fn hidden_paths(private: &PrivatePaths, registry_dir: &Path, runtime_dir: &Path) -> Vec<PathBuf> {
    private
        .paths()
        .cloned()
        .chain([
            registry_dir.to_path_buf(),
            runtime_dir.join("bus"),
            runtime_dir.join("systemd"),
        ])
        .collect()
}

/// Prepare a user unit that runs `argv` through the static exec helper, with
/// `registry_dir`, `extra_hidden` and the private paths hidden, and
/// `read_only_paths` mounted read-only. `registry_dir` must come from
/// [`registry_dir`], and `runtime_dir` from [`runtime_dir`].
#[allow(clippy::too_many_arguments)]
pub(super) fn invocation(
    host: &HostEnv,
    runtime_dir: &Path,
    registry_dir: &Path,
    private: &PrivatePaths,
    extra_hidden: &[PathBuf],
    read_only_paths: &[PathBuf],
    unit: &str,
    work_dir: &Path,
    helper: &Path,
    status: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    policy: &landlock::LandlockPolicy,
    timeout: Duration,
) -> io::Result<Invocation> {
    if argv.is_empty() || env.is_empty() || !runtime_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native unit needs a command, environment and absolute runtime directory",
        ));
    }
    if !work_dir.is_absolute() || !helper.is_absolute() || !status.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "native unit paths must be absolute",
        ));
    }
    let mut hidden = hidden_paths(private, registry_dir, runtime_dir);
    hidden.extend(extra_hidden.iter().cloned());
    refuse_hidden_agent(env, &hidden)?;
    // The unit must reach its directory, helper and status file, so none of them
    // can sit under a hidden path.
    for (what, path) in [
        ("run directory", work_dir),
        ("exec helper", helper),
        ("status file", status),
    ] {
        if let Some(hide) = hidden.iter().find(|hide| path.starts_with(hide)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "native run {what} {} is under {}, which native runs cannot see",
                    path.display(),
                    hide.display()
                ),
            ));
        }
    }
    for path in read_only_paths {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read-only path must be absolute",
            ));
        }
        for (what, writable) in [("run directory", work_dir), ("status file", status)] {
            if writable.starts_with(path) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "native run {what} {} is under {}, which is read-only to native runs",
                        writable.display(),
                        path.display()
                    ),
                ));
            }
        }
    }
    let mut env = env.clone();
    if !env.contains_key("GIT_SSH_COMMAND") {
        if let Ok(command) = std::env::var("GIT_SSH_COMMAND") {
            env.insert("GIT_SSH_COMMAND".into(), command);
        }
    }
    configure_git_ssh(&mut env, &host.home)?;
    // The Landlock layer the exec helper applies to the workload child
    // comes from `policy` (trusted settings only; see `runs::landlock`),
    // never from the run environment staged below.
    let input = stage_helper_env(&env)?;
    let mut cmd = systemd_run(host, runtime_dir, unit);
    for path in &hidden {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "private path must be absolute",
            ));
        }
        cmd.arg(property("InaccessiblePaths", path, true));
    }
    for path in read_only_paths {
        cmd.arg(property("ReadOnlyPaths", path, false));
    }
    cmd.arg(raw_property("WorkingDirectory", work_dir))
        .arg("--")
        .arg(systemd_argument(helper.as_os_str()))
        .arg(EXEC_WAIT_SUBCOMMAND)
        .arg(systemd_argument(status.as_os_str()))
        .arg("--landlock");
    if policy.scope_abstract {
        cmd.arg("--landlock-abstract");
    }
    for socket in &policy.sockets {
        // Socket paths cross systemd like every other argument: a `$`
        // in the path must reach the helper literally, not expand.
        let token = format!(
            "--landlock-sock={}:{}:{}:{}",
            socket.ino,
            socket.dev,
            socket.uid,
            socket.path.display()
        );
        cmd.arg(systemd_argument(OsStr::new(&token)));
    }
    cmd.args(["--read-env", "--"])
        .args(argv.iter().map(|arg| systemd_argument(OsStr::new(arg))));
    Ok(Invocation::new(cmd, "native transient unit", timeout).with_input(Some(input)))
}

/// Bypass system SSH configuration, whose root-owned includes appear owned by
/// nobody in the unit's user namespace. `-F` also suppresses system config;
/// the owner's config remains in effect when present.
fn configure_git_ssh(env: &mut BTreeMap<String, String>, home: &Path) -> io::Result<()> {
    if env.contains_key("GIT_SSH_COMMAND") {
        return Ok(());
    }
    let config = home.join(".ssh/config");
    let config = match fs::metadata(&config) {
        Ok(_) => config.as_path(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Path::new("/dev/null"),
        Err(error) => return Err(error),
    };
    let config = config.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "SSH config path is not UTF-8")
    })?;
    // Git executes this value through a shell. Quote the whole path, including
    // single quotes, so spaces and shell metacharacters remain literal.
    let quoted = config.replace('\'', "'\\''");
    env.insert("GIT_SSH_COMMAND".into(), format!("ssh -F '{quoted}'"));
    Ok(())
}

/// The forwarded SSH agent must stay reachable (private git dependencies need
/// it), so an agent socket under a hidden path is refused, not silently lost.
fn refuse_hidden_agent(env: &BTreeMap<String, String>, hidden: &[PathBuf]) -> io::Result<()> {
    let Some(socket) = env.get("SSH_AUTH_SOCK") else {
        return Ok(());
    };
    match hidden.iter().find(|path| Path::new(socket).starts_with(path)) {
        Some(path) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "SSH_AUTH_SOCK {socket} is under {}, which native runs cannot see; move the agent socket out of it",
                path.display()
            ),
        )),
        None => Ok(()),
    }
}

/// Check that the user manager applies the hide set. A sentinel directory in
/// the runtime directory is hidden with the same set, and a command in the
/// unit must not see its file. Any other failure means the set cannot be
/// applied here, so native runs are refused.
pub(crate) fn probe(
    host: &HostEnv,
    runtime_dir: &Path,
    registry_dir: &Path,
    private: &PrivatePaths,
) -> Result<(), String> {
    landlock::probe_abi()?;
    probe_unit(host, runtime_dir, registry_dir, private)
}

/// The unit half of [`probe`], split out so fake-manager tests can run it
/// on kernels without Landlock ABI 9.
fn probe_unit(
    host: &HostEnv,
    runtime_dir: &Path,
    registry_dir: &Path,
    private: &PrivatePaths,
) -> Result<(), String> {
    let sentinel = create_probe_dir(runtime_dir, probe_names())
        .map_err(|error| format!("cannot create the isolation probe: {error}"))?;
    let hidden_sentinel = sentinel.join("hidden");
    let ro_sentinel = sentinel.join("ro");
    // Only the directory created above is removed. Nothing else at its path is touched.
    let result = fs::create_dir(&hidden_sentinel)
        .and_then(|()| fs::create_dir(&ro_sentinel))
        .and_then(|()| fs::write(hidden_sentinel.join("secret"), b"probe"))
        .map_err(|error| format!("cannot create the isolation probe: {error}"))
        .and_then(|()| {
            run_probe(
                host,
                runtime_dir,
                registry_dir,
                private,
                &hidden_sentinel,
                &ro_sentinel,
            )
        });
    let _ = fs::remove_dir_all(&sentinel);
    result
}

/// Candidate names for the probe directory: random, so no path can be predicted.
fn probe_names() -> impl Iterator<Item = String> {
    let nonce = RandomState::new().build_hasher().finish();
    (0..PROBE_NAME_ATTEMPTS).map(move |attempt| format!("barge-probe-{nonce:016x}-{attempt}"))
}

/// Create the first candidate directory that does not already exist. Creation is
/// exclusive, so a file, directory or link at a candidate's path is skipped and
/// never adopted or removed.
fn create_probe_dir(
    runtime_dir: &Path,
    names: impl IntoIterator<Item = String>,
) -> io::Result<PathBuf> {
    for name in names {
        let path = runtime_dir.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free probe directory name",
    ))
}

fn run_probe(
    host: &HostEnv,
    runtime_dir: &Path,
    registry_dir: &Path,
    private: &PrivatePaths,
    hidden_sentinel: &Path,
    ro_sentinel: &Path,
) -> Result<(), String> {
    let mut hidden = hidden_paths(private, registry_dir, runtime_dir);
    hidden.push(hidden_sentinel.to_path_buf());
    let unit = unique_unit(&format!("{UNIT_PREFIX}probe-"));
    let mut cmd = systemd_run(host, runtime_dir, &unit);
    for path in &hidden {
        cmd.arg(property("InaccessiblePaths", path, true));
    }
    cmd.arg(property("ReadOnlyPaths", ro_sentinel, false));
    cmd.arg("--")
        .arg("/bin/sh")
        .arg("-c")
        .arg(systemd_argument(OsStr::new(PROBE_SCRIPT)))
        .arg("barge-probe")
        .arg(systemd_argument(hidden_sentinel.as_os_str()))
        .arg(systemd_argument(ro_sentinel.as_os_str()));
    let output = Invocation::new(cmd, "isolation probe", PROBE_TIMEOUT)
        .output()
        .map_err(|error| format!("cannot start the isolation probe: {error}"))?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(PROBE_VISIBLE) => Err(
            "the user manager did not hide barged's paths from a native run; native runs are refused".to_string(),
        ),
        Some(PROBE_WRITABLE) => Err(
            "the user manager did not make read-only paths unwritable to a native run; native runs are refused".to_string(),
        ),
        _ => Err(format!(
            "the user manager cannot apply the hide set ({}): {}; native runs are refused",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// `systemd-run` with the environment the manager needs, and no command yet.
fn systemd_run(host: &HostEnv, runtime_dir: &Path, unit: &str) -> Command {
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
    cmd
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
        let env = BTreeMap::from([
            ("SECRET".into(), "secret value\nsecond line".into()),
            ("GIT_SSH_COMMAND".into(), "custom ssh".into()),
        ]);
        let argv = vec!["/bin/echo".into(), "$HOME".into()];
        // A granted socket whose path contains `$`: the token must reach
        // systemd escaped (`$$`), like every other argument.
        let short = temp.short_alias().expect("short alias");
        let agent_socket = short.child("agent $sock");
        let _agent_listener =
            std::os::unix::net::UnixListener::bind(&agent_socket).expect("agent socket");
        let agent_meta = fs::metadata(&agent_socket).expect("agent metadata");
        let pinned_agent = {
            use std::os::unix::fs::MetadataExt;
            landlock::GrantedSocket {
                path: agent_socket.clone(),
                ino: agent_meta.ino(),
                dev: agent_meta.dev(),
                uid: agent_meta.uid(),
            }
        };
        let policy = landlock::LandlockPolicy {
            sockets: vec![pinned_agent.clone()],
            scope_abstract: true,
        };
        let logs = temp.child("barged logs");
        let mirrors = temp.child("barged mirrors");
        let launch = invocation(
            &host,
            &runtime,
            &registry,
            &private,
            std::slice::from_ref(&logs),
            std::slice::from_ref(&mirrors),
            "barge-run-cmd-1",
            &work,
            &helper,
            &status,
            &argv,
            &env,
            &policy,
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
            property("InaccessiblePaths", &logs, true)
                .into_string()
                .unwrap(),
            property("ReadOnlyPaths", &mirrors, false)
                .into_string()
                .unwrap(),
            format!("--property=WorkingDirectory={}", work.display()),
            "--".into(),
            helper.display().to_string(),
            "__exec-wait".into(),
            status.display().to_string(),
            "--landlock".into(),
            "--landlock-abstract".into(),
            format!(
                "--landlock-sock={}:{}:{}:{}",
                pinned_agent.ino,
                pinned_agent.dev,
                pinned_agent.uid,
                agent_socket.display(),
            )
            .replace('$', "$$"),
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
        assert_eq!(
            &frame[8..],
            b"GIT_SSH_COMMAND=custom ssh\0SECRET=secret value\nsecond line\0"
        );
        assert_eq!(
            property("InaccessiblePaths", Path::new("/a b%\"\\c"), true),
            "--property=InaccessiblePaths=\"-/a b%\\\"\\\\c\""
        );
    }
    #[test]
    fn git_ssh_uses_owner_config_and_respects_an_override() {
        let temp = barge::testing::TempDir::new("native-unit-ssh").unwrap();
        let home = temp.child("home 'quoted' space");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/config"), "Host example\n  User owner\n").unwrap();
        let mut env = BTreeMap::new();
        configure_git_ssh(&mut env, &home).unwrap();
        let output = Command::new("/bin/sh")
            .args(["-c", &format!("{} -G example", env["GIT_SSH_COMMAND"])])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "user owner"));
        env.insert("GIT_SSH_COMMAND".into(), "operator command".into());
        configure_git_ssh(&mut env, &home).unwrap();
        assert_eq!(env["GIT_SSH_COMMAND"], "operator command");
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
                &[],
                &[],
                "test",
                work,
                helper,
                status,
                args,
                env,
                &landlock::LandlockPolicy::empty(),
                Duration::from_secs(5),
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    /// The static helper grants only the exact pinned socket inode:
    /// a replacement socket at the pinned path, and a symlink at the
    /// granted path, both get no rule.
    #[cfg(has_static_exec_helper)]
    #[test]
    fn helper_anchors_socket_grants_to_the_pinned_inode() {
        if !landlock::supported() {
            eprintln!("skipped: this kernel has no Landlock ABI 9");
            return;
        }
        if !Path::new("/usr/bin/python3").exists() {
            eprintln!("skipped: /usr/bin/python3 is not installed");
            return;
        }
        let temp = barge::testing::TempDir::new("barged-helper-anchor").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let helper = temp.child("helper");
        fs::write(
            &helper,
            include_bytes!(concat!(env!("OUT_DIR"), "/barged-exec-static")),
        )
        .expect("write helper");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).expect("helper mode");
        let socket_path = short.child("anchored.sock");
        let _first = std::os::unix::net::UnixListener::bind(&socket_path).expect("bind socket");
        let pin_for = |path: &Path| {
            let trusted =
                BTreeMap::from([("SSH_AUTH_SOCK".to_string(), path.display().to_string())]);
            landlock::policy_from_trusted(&trusted)
                .sockets
                .into_iter()
                .next()
                .expect("one pinned socket")
        };
        let token_for = |pinned: &landlock::GrantedSocket| {
            format!(
                "--landlock-sock={}:{}:{}:{}",
                pinned.ino,
                pinned.dev,
                pinned.uid,
                pinned.path.display()
            )
        };
        let connect_script = "import socket,sys\ns=socket.socket(socket.AF_UNIX)\ntry:\n s.connect(sys.argv[1]); print(0)\nexcept OSError as e:\n print(e.errno)";
        let connect_errno = |token: &str, target: &Path, label: &str| -> String {
            let status = temp.child(&format!("anchor-status-{label}"));
            let output = std::process::Command::new(&helper)
                .arg("__exec-wait")
                .arg(&status)
                .args(["--landlock", "--landlock-abstract", token, "--"])
                .args(["/usr/bin/python3", "-c", connect_script])
                .arg(target)
                .output()
                .expect("helper run");
            assert!(output.status.success(), "helper failed for {label}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let pin = pin_for(&socket_path);
        assert_eq!(connect_errno(&token_for(&pin), &socket_path, "match"), "0");
        // Replace the socket at the pinned path: the old pin grants
        // nothing to the replacement.
        fs::remove_file(&socket_path).expect("unlink socket path");
        let _replacement =
            std::os::unix::net::UnixListener::bind(&socket_path).expect("bind replacement");
        assert_eq!(
            connect_errno(&token_for(&pin), &socket_path, "replaced"),
            "13",
            "replacement socket must be denied"
        );
        // A symlink at the granted path (pinning the target's identity)
        // is refused by the helper's O_NOFOLLOW open.
        let victim = short.child("victim.sock");
        let _victim = std::os::unix::net::UnixListener::bind(&victim).expect("bind victim");
        let link = short.child("link.sock");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        let mut link_pin = pin_for(&victim);
        link_pin.path = link.clone();
        assert_eq!(
            connect_errno(&token_for(&link_pin), &link, "symlink"),
            "13",
            "symlinked path must be denied"
        );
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
            &[],
            &[],
            "barge-run-cmd-status",
            temp.path(),
            &helper,
            &status,
            &args,
            &env,
            &landlock::LandlockPolicy::empty(),
            Duration::from_secs(5),
        )
        .unwrap()
        .output()
        .unwrap();
        if landlock::supported() {
            assert_eq!(output.stdout, b"private value\n");
            assert_eq!(fs::read_to_string(status).unwrap().trim(), "exit 23");
        } else {
            // Below Landlock ABI 9 the helper refuses before exec; the
            // workload never runs and the status file says why. An older
            // ABI yields EOPNOTSUPP (95); a kernel without or blocking
            // the syscall yields that syscall's own errno.
            assert_eq!(output.stdout, b"");
            let recorded = fs::read_to_string(status).unwrap();
            let recorded = recorded.trim();
            if landlock::abi_version() >= 0 {
                assert_eq!(recorded, "spawn_error errno 95");
            } else {
                assert!(
                    recorded.starts_with("spawn_error errno "),
                    "expected a spawn_error refusal, got {recorded:?}"
                );
            }
        }
    }

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn registry_dir_follows_the_barge_cli_order() {
        assert_eq!(
            registry_dir_from(lookup(&[
                ("BARGE_STATE_DIR", "/a"),
                ("XDG_STATE_HOME", "/x"),
                ("HOME", "/h"),
            ])),
            Ok(PathBuf::from("/a"))
        );
        assert_eq!(
            registry_dir_from(lookup(&[("XDG_STATE_HOME", "/x"), ("HOME", "/h")])),
            Ok(PathBuf::from("/x/barge"))
        );
        assert_eq!(
            registry_dir_from(lookup(&[("BARGE_STATE_DIR", ""), ("HOME", "/h")])),
            Ok(PathBuf::from("/h/.local/state/barge"))
        );
        assert!(registry_dir_from(lookup(&[("BARGE_STATE_DIR", "relative")])).is_err());
        assert!(registry_dir_from(lookup(&[])).is_err());
    }

    #[test]
    fn runtime_dir_must_be_an_absolute_user_manager_path() {
        assert_eq!(
            runtime_dir_from(lookup(&[("XDG_RUNTIME_DIR", "/run/user/1000")])),
            Ok(PathBuf::from("/run/user/1000"))
        );
        assert!(runtime_dir_from(lookup(&[])).is_err());
        assert!(runtime_dir_from(lookup(&[("XDG_RUNTIME_DIR", "run")])).is_err());
    }

    #[test]
    fn an_agent_socket_under_a_hidden_path_is_refused_and_one_beside_it_is_kept() {
        let temp = barge::testing::TempDir::new("native-unit-agent").expect("temp dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: "/usr/bin:/bin".into(),
            user: "tester".into(),
            transient_units: true,
        };
        let private = PrivatePaths::new(
            vec![PathBuf::from("/state")],
            vec![PathBuf::from("/state/control.sock")],
        );
        let call = |socket: &str| {
            let env = BTreeMap::from([
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("SSH_AUTH_SOCK".to_string(), socket.to_string()),
            ]);
            invocation(
                &host,
                Path::new("/run/user/1000"),
                Path::new("/registry"),
                &private,
                &[],
                &[],
                "barge-run-cmd-agent",
                Path::new("/work"),
                Path::new("/helper"),
                Path::new("/status"),
                &["/bin/true".to_string()],
                &env,
                &landlock::LandlockPolicy::empty(),
                Duration::from_secs(5),
            )
        };

        assert!(call("/run/user/1000/keyring/ssh").is_ok());
        for hidden in [
            "/run/user/1000/bus",
            "/run/user/1000/systemd/agent.sock",
            "/state/agent.sock",
            "/registry/agent.sock",
        ] {
            let error = call(hidden).expect_err("a hidden agent socket must be refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("SSH_AUTH_SOCK"), "{error}");
        }
    }

    /// A probe whose unit cannot start, because the unit tools are not on PATH,
    /// refuses native runs rather than running them unisolated.
    #[test]
    fn probe_refuses_when_the_unit_tools_are_missing() {
        let temp = barge::testing::TempDir::new("native-unit-probe-missing").expect("temp dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: temp.child("empty-bin").display().to_string(),
            user: "tester".into(),
            transient_units: true,
        };
        let runtime = temp.child("runtime");
        fs::create_dir_all(&runtime).expect("runtime dir");
        let error = probe_unit(
            &host,
            &runtime,
            &temp.child("registry"),
            &PrivatePaths::default(),
        )
        .expect_err("no systemd-run means the hide set cannot be applied");
        assert!(
            error.contains("cannot start the isolation probe"),
            "{error}"
        );
    }

    /// A user manager that runs the probe's command without hiding its sentinel
    /// (the fake `systemd-run` does exactly that) must be refused.
    #[test]
    fn probe_refuses_a_user_manager_that_leaves_the_sentinel_visible() {
        let temp = barge::testing::TempDir::new("native-unit-probe-visible").expect("temp dir");
        let bin_dir = temp.folder("bin").expect("bin dir");
        let state = temp.child("state");
        super::super::transient::fakes::install(&bin_dir, &state);
        let runtime = temp.child("runtime");
        fs::create_dir_all(&runtime).expect("runtime dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: format!("{}:/usr/bin:/bin", bin_dir.display()),
            user: "tester".into(),
            transient_units: true,
        };
        let error = probe_unit(
            &host,
            &runtime,
            &temp.child("registry"),
            &PrivatePaths::default(),
        )
        .expect_err("a visible sentinel must refuse native runs");
        assert!(error.contains("did not hide"), "{error}");
        assert!(
            fs::read_dir(&runtime).expect("runtime").count() == 0,
            "the probe removes its sentinel"
        );
    }

    /// A directory, file or link already at a candidate name is never adopted,
    /// emptied or removed: the probe moves on to a name nothing holds.
    #[test]
    fn probe_directory_is_never_taken_from_an_existing_path() {
        let temp = barge::testing::TempDir::new("native-unit-probe-dir").expect("temp dir");
        let runtime = temp.child("runtime");
        fs::create_dir_all(runtime.join("taken")).expect("taken dir");
        fs::write(runtime.join("taken/keep"), b"not ours").expect("keep file");
        let target = temp.child("link target");
        fs::create_dir_all(&target).expect("link target");
        fs::write(target.join("keep"), b"not ours either").expect("target file");
        std::os::unix::fs::symlink(&target, runtime.join("linked")).expect("symlink");

        let created = create_probe_dir(&runtime, ["taken", "linked", "fresh"].map(String::from))
            .expect("a free name");
        assert_eq!(created, runtime.join("fresh"));
        assert!(created.is_dir());
        assert_eq!(fs::read(runtime.join("taken/keep")).unwrap(), b"not ours");
        assert_eq!(
            fs::read(target.join("keep")).unwrap(),
            b"not ours either",
            "a link at a candidate name must not be followed"
        );
    }

    #[test]
    fn probe_directory_fails_without_touching_taken_names_when_none_is_free() {
        let temp = barge::testing::TempDir::new("native-unit-probe-full").expect("temp dir");
        let runtime = temp.child("runtime");
        fs::create_dir_all(runtime.join("taken")).expect("taken dir");
        fs::write(runtime.join("taken/keep"), b"not ours").expect("keep file");

        let error =
            create_probe_dir(&runtime, ["taken"].map(String::from)).expect_err("no free name");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(runtime.join("taken/keep")).unwrap(), b"not ours");
    }

    #[test]
    fn probe_names_are_random_and_distinct() {
        let names: Vec<String> = probe_names().collect();
        assert_eq!(names.len(), PROBE_NAME_ATTEMPTS as usize);
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        assert!(names.iter().all(|name| name.starts_with("barge-probe-")));
        assert!(
            !names
                .iter()
                .any(|name| name == &format!("barge-probe-{}", std::process::id())),
            "the probe name must not be the predictable PID form"
        );
    }

    /// Run the probe's own script under every POSIX shell available, without
    /// systemd: a visible sentinel exits [`PROBE_VISIBLE`], a writable
    /// read-only folder [`PROBE_WRITABLE`], and an unwritable one 0 with its
    /// stderr suppressed. The unwritable folder is a regular file used as a
    /// directory, so the redirection fails (ENOTDIR) even for root, where
    /// folder permissions would not. This guards the `:`-form regression:
    /// under `bash --posix` a failed redirection on the special built-in
    /// `:` ended the shell with status 1 instead of reaching `exit 0`.
    #[test]
    fn probe_script_behaves_in_any_posix_sh() {
        use std::process::Command;

        fn find_on_path(name: &str) -> Option<PathBuf> {
            let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default();
            dirs.push("/bin".into());
            dirs.push("/usr/bin".into());
            dirs.into_iter()
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        }

        let temp = barge::testing::TempDir::new("native-unit-probe-script").expect("temp dir");
        let visible = temp.folder("visible").expect("visible dir");
        fs::write(visible.join("secret"), b"probe").expect("secret");
        let empty = temp.folder("empty").expect("empty dir");
        let writable = temp.folder("writable").expect("writable dir");
        let blocker = temp.child("blocker");
        fs::write(&blocker, b"not a directory").expect("blocker file");

        let mut shells: Vec<(String, Vec<String>)> = vec![("/bin/sh".to_string(), Vec::new())];
        for (name, args) in [("bash", vec!["--posix".to_string()]), ("dash", Vec::new())] {
            match find_on_path(name) {
                Some(path) => shells.push((path.display().to_string(), args)),
                None if name == "bash" && cfg!(target_os = "linux") => {
                    // A missing bash on Linux must fail loudly, not vanish
                    // into captured output as a silent skip.
                    panic!("bash is required on Linux for probe script coverage");
                }
                None => eprintln!("probe script coverage: {name} not found, not run"),
            }
        }
        for (shell, prefix) in &shells {
            let run = |hidden: &Path, ro: &Path| {
                Command::new(shell)
                    .args(prefix)
                    .args(["-c", PROBE_SCRIPT, "barge-probe"])
                    .arg(hidden)
                    .arg(ro)
                    .output()
                    .unwrap_or_else(|error| panic!("{shell} must run: {error}"))
            };
            let output = run(&visible, &writable);
            assert_eq!(
                output.status.code(),
                Some(PROBE_VISIBLE),
                "{shell}: a visible sentinel must exit {PROBE_VISIBLE}, stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            let output = run(&empty, &writable);
            assert_eq!(
                output.status.code(),
                Some(PROBE_WRITABLE),
                "{shell}: a writable read-only folder must exit {PROBE_WRITABLE}, stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            let output = run(&empty, &blocker);
            assert_eq!(
                output.status.code(),
                Some(0),
                "{shell}: an unwritable read-only folder must exit 0, stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.stderr.is_empty(),
                "{shell}: the failed write check must suppress stderr, got {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn disable_dumping_makes_the_process_non_dumpable() {
        crate::disable_dumping().expect("prctl");
        // SAFETY: PR_GET_DUMPABLE takes no pointers and only reads this process's attribute.
        let dumpable = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
        assert_eq!(dumpable, 0, "barged must not be dumpable");
    }

    /// The real-host probe table, from the design's hadron probes. Run on a host
    /// with a user manager, never on the live daemon's state:
    /// `BARGE_ISOLATION_HOST_TEST=1 oxide test -p barged native_unit -- --ignored --nocapture`.
    /// Fixture paths only: names with a space and a percent sign, and the barge
    /// registry nested in the state directory so the hide entries overlap.
    #[cfg(has_static_exec_helper)]
    #[test]
    #[ignore = "needs a user manager; run on hadron with BARGE_ISOLATION_HOST_TEST=1"]
    fn host_probe_table() {
        use std::io::BufRead;
        use std::os::unix::net::UnixListener;
        use std::process::{Command, Stdio};

        if std::env::var_os("BARGE_ISOLATION_HOST_TEST").is_none() {
            eprintln!("skipped: set BARGE_ISOLATION_HOST_TEST=1 on a host with a user manager");
            return;
        }
        let temp = barge::testing::TempDir::new("native-unit-host").expect("temp dir");
        // Socket paths are capped near 108 bytes, however deep $TMPDIR is.
        let short = temp.short_alias().expect("short alias");
        let state = short.child("barged state %d");
        let registry = state.join("barge registry");
        let config = short.child("barged config");
        let home = short.child("home");
        for dir in [&state, &registry, &config, &home] {
            fs::create_dir_all(dir).expect("fixture dir");
        }
        let clients = state.join("clients.json");
        fs::write(&clients, b"paired-client-key").expect("clients");
        fs::write(config.join("config.json"), b"{}").expect("config");
        let outbound_key = registry.join("machines.key");
        fs::write(&outbound_key, b"outbound-key").expect("registry key");
        let control = state.join("control.sock");
        let _control = UnixListener::bind(&control).expect("control socket");
        let agent = short.child("ssh agent %s.sock");
        let _agent = UnixListener::bind(&agent).expect("agent socket");
        // A pathname socket that is neither hidden nor allow-listed: only
        // the Landlock layer can refuse it.
        let denied = short.child("denied.sock");
        let _denied = UnixListener::bind(&denied).expect("denied socket");

        let runtime = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR from the user manager"),
        );
        let bus = runtime.join("bus");
        let private = PrivatePaths::new(vec![state.clone(), config.clone()], vec![control.clone()]);
        let host = HostEnv {
            home: home.clone(),
            path: "/usr/bin:/bin".into(),
            user: std::env::var("USER").unwrap_or_else(|_| "tester".into()),
            transient_units: true,
        };
        let helper = temp.child("barged-exec-helper");
        fs::write(
            &helper,
            include_bytes!(concat!(env!("OUT_DIR"), "/barged-exec-static")),
        )
        .expect("helper");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).expect("helper mode");

        probe(&host, &runtime, &registry, &private).expect("the user manager applies the hide set");
        eprintln!("probe: the user manager applies the hide set");

        let env = |agent: Option<&Path>| {
            let mut env = BTreeMap::from([
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), home.display().to_string()),
                ("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string()),
                (
                    "DBUS_SESSION_BUS_ADDRESS".to_string(),
                    format!("unix:path={}", bus.display()),
                ),
            ]);
            if let Some(agent) = agent {
                env.insert("SSH_AUTH_SOCK".to_string(), agent.display().to_string());
            }
            env
        };
        let connect = |path: &Path| {
            vec![
                "/usr/bin/python3".to_string(),
                "-c".to_string(),
                "import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])"
                    .to_string(),
                path.display().to_string(),
            ]
        };
        let shell = |script: &str, arg: &Path| {
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                script.to_string(),
                "sh".to_string(),
                arg.display().to_string(),
            ]
        };
        let mut sequence = 0;
        let mut in_unit = |argv: Vec<String>,
                           env: BTreeMap<String, String>,
                           policy: &landlock::LandlockPolicy|
         -> bool {
            sequence += 1;
            let status = temp.child(&format!("status-{sequence}"));
            let output = invocation(
                &host,
                &runtime,
                &registry,
                &private,
                &[],
                &[],
                &format!("barge-run-probe-table-{sequence}"),
                temp.path(),
                &helper,
                Path::new(&status),
                &argv,
                &env,
                policy,
                Duration::from_secs(60),
            )
            .expect("unit invocation")
            .output()
            .expect("unit output");
            if !output.status.success() {
                eprintln!(
                    "unit command failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            output.status.success()
        };
        // Like `in_unit`, but with a chosen work directory and unit name,
        // returning the output for errno-reporting workloads.
        let unit_output = |work_dir: &Path,
                           unit: &str,
                           argv: Vec<String>,
                           env: BTreeMap<String, String>,
                           policy: &landlock::LandlockPolicy| {
            invocation(
                &host,
                &runtime,
                &registry,
                &private,
                &[],
                &[],
                unit,
                work_dir,
                &helper,
                Path::new(&temp.child(&format!("status-{unit}"))),
                &argv,
                &env,
                policy,
                Duration::from_secs(180),
            )
            .expect("unit invocation")
            .output()
            .expect("unit output")
        };
        let plain = |argv: &[String], env: &BTreeMap<String, String>| -> bool {
            Command::new(&argv[0])
                .env_clear()
                .envs(env)
                .args(&argv[1..])
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        };

        // Each row: (check, whether the plain shell succeeds, whether the unit does).
        let mut rows: Vec<(&str, Option<bool>, bool)> = Vec::new();
        let plain_env = env(None);
        // Trusted settings for Landlock grants: the fixture agent
        // socket for the agent row. The
        // run environment above is never used to derive grants.
        let trusted_plain = BTreeMap::from([("HOME".to_string(), home.display().to_string())]);
        let plain_policy = landlock::policy_from_trusted(&trusted_plain);
        let mut trusted_agent = trusted_plain.clone();
        trusted_agent.insert("SSH_AUTH_SOCK".to_string(), agent.display().to_string());
        let agent_policy = landlock::policy_from_trusted(&trusted_agent);
        rows.push((
            "read clients.json",
            Some(plain(&shell("cat \"$1\" >/dev/null", &clients), &plain_env)),
            in_unit(
                shell("cat \"$1\" >/dev/null 2>&1", &clients),
                plain_env.clone(),
                &plain_policy,
            ),
        ));
        rows.push((
            "connect control.sock",
            Some(plain(&connect(&control), &plain_env)),
            in_unit(connect(&control), plain_env.clone(), &plain_policy),
        ));
        rows.push((
            "connect user bus",
            Some(plain(&connect(&bus), &plain_env)),
            in_unit(connect(&bus), plain_env.clone(), &plain_policy),
        ));
        let nested = vec![
            "systemd-run".to_string(),
            "--user".to_string(),
            "--quiet".to_string(),
            "--collect".to_string(),
            "--wait".to_string(),
            "--pipe".to_string(),
            "/bin/true".to_string(),
        ];
        rows.push((
            "nested systemd-run --user",
            Some(plain(&nested, &plain_env)),
            in_unit(nested, plain_env.clone(), &plain_policy),
        ));
        // The test process stands in for barged, which is non-dumpable from
        // startup (`main.rs` calls `disable_dumping` before anything else).
        // This test runs unprivileged: as root, CAP_SYS_PTRACE bypasses the
        // dumpable check, so the plain-after denial below is only asserted
        // for a non-root user.
        // This row's plain-shell baseline therefore cannot assert `true`
        // like the others: sampled after non-dumpable is set — here, or
        // earlier by `disable_dumping_makes_the_process_non_dumpable` when
        // the suite runs in one process — a plain same-uid shell is denied
        // too, exactly as against real barged. Sample the baseline before
        // disabling, then assert both denials below instead.
        let proc_root = PathBuf::from(format!("/proc/{}/root", std::process::id()));
        // SAFETY: PR_GET_DUMPABLE takes no pointers and only reads this process's attribute.
        let dumpable_before = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) } == 1;
        let proc_plain_before = plain(&shell("ls \"$1\" >/dev/null 2>&1", &proc_root), &plain_env);
        crate::disable_dumping().expect("PR_SET_DUMPABLE=0");
        let proc_plain_after = plain(&shell("ls \"$1\" >/dev/null 2>&1", &proc_root), &plain_env);
        let proc_unit = in_unit(
            shell("ls \"$1\" >/dev/null 2>&1", &proc_root),
            plain_env.clone(),
            &plain_policy,
        );
        eprintln!(
            "read /proc/<barged>/root: dumpable_before={dumpable_before} plain_before={proc_plain_before} plain_after_non_dumpable={proc_plain_after} unit={proc_unit}"
        );
        rows.push((
            "read /proc/<barged>/root",
            Some(proc_plain_before),
            proc_unit,
        ));
        rows.push((
            "read the barge registry key",
            Some(plain(
                &shell("cat \"$1\" >/dev/null", &outbound_key),
                &plain_env,
            )),
            in_unit(
                shell("cat \"$1\" >/dev/null 2>&1", &outbound_key),
                plain_env.clone(),
                &plain_policy,
            ),
        ));
        let agent_env = env(Some(&agent));
        rows.push((
            "connect the forwarded SSH agent",
            None,
            in_unit(
                vec![
                    "/usr/bin/python3".to_string(),
                    "-c".to_string(),
                    "import os,socket; s=socket.socket(socket.AF_UNIX); s.connect(os.environ[\"SSH_AUTH_SOCK\"])".to_string(),
                ],
                agent_env,
                &agent_policy,
            ),
        ));

        // Use the actual owner's home and agent for the SSH checks; the hide
        // checks above remain confined to their own fixture paths.
        let owner_home = PathBuf::from(std::env::var_os("HOME").expect("owner HOME"));
        let mut ssh_env = env(None);
        ssh_env.insert("HOME".into(), owner_home.display().to_string());
        if let Ok(socket) = std::env::var("SSH_AUTH_SOCK") {
            ssh_env.insert("SSH_AUTH_SOCK".into(), socket);
        }
        let mut trusted_ssh =
            BTreeMap::from([("HOME".to_string(), owner_home.display().to_string())]);
        if let Ok(socket) = std::env::var("SSH_AUTH_SOCK") {
            trusted_ssh.insert("SSH_AUTH_SOCK".into(), socket);
        }
        let ssh_policy = landlock::policy_from_trusted(&trusted_ssh);
        // invocation uses host.home to select the owner's config.
        let ssh_host = HostEnv {
            home: owner_home,
            ..host.clone()
        };
        let ssh_check = |argv: Vec<String>,
                         sequence: &str,
                         env: &BTreeMap<String, String>,
                         policy: &landlock::LandlockPolicy| {
            let output = invocation(
                &ssh_host,
                &runtime,
                &registry,
                &private,
                &[],
                &[],
                &format!("barge-run-probe-ssh-{sequence}"),
                temp.path(),
                &helper,
                &temp.child(&format!("ssh-status-{sequence}")),
                &argv,
                env,
                policy,
                Duration::from_secs(60),
            )
            .expect("SSH unit invocation")
            .output()
            .expect("SSH unit output");
            eprintln!("{sequence}: {}", output.status);
            eprintln!("{}", String::from_utf8_lossy(&output.stdout));
            eprintln!("{}", String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "{sequence} failed");
        };
        ssh_check(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "eval \"exec $GIT_SSH_COMMAND -G github.com\" >/dev/null".into(),
            ],
            "ssh-config",
            &ssh_env,
            &ssh_policy,
        );
        if std::env::var_os("BARGE_ISOLATION_HOST_TEST_SSH").is_some() {
            let repository = std::env::var("BARGE_ISOLATION_HOST_TEST_SSH_REPO")
                .unwrap_or_else(|_| "ssh://git@github.com/inflatable-cookie/praxis.git".into());
            ssh_check(
                vec![
                    "git".into(),
                    "ls-remote".into(),
                    "--exit-code".into(),
                    repository,
                    "HEAD".into(),
                ],
                "ssh-fetch",
                &ssh_env,
                &ssh_policy,
            );
        }
        // Key-file SSH with no agent: set
        // BARGE_ISOLATION_HOST_TEST_SSH_KEY to an identity file the
        // repository accepts. The agent socket is removed from the run
        // environment and no socket grant is made, so only the key file
        // and TCP can carry the fetch.
        if let Ok(key) = std::env::var("BARGE_ISOLATION_HOST_TEST_SSH_KEY") {
            let repository = std::env::var("BARGE_ISOLATION_HOST_TEST_SSH_REPO")
                .unwrap_or_else(|_| "ssh://git@github.com/inflatable-cookie/praxis.git".into());
            let mut key_env = ssh_env.clone();
            key_env.remove("SSH_AUTH_SOCK");
            let quoted = key.replace('\'', "'\\''");
            // Extra operator-supplied ssh options (for example a local
            // ephemeral sshd's host-key settings) trail the key options.
            let opts = std::env::var("BARGE_ISOLATION_HOST_TEST_SSH_OPTS")
                .map(|opts| format!(" {opts}"))
                .unwrap_or_default();
            key_env.insert(
                "GIT_SSH_COMMAND".to_string(),
                // `-F /dev/null` keeps system config drop-ins (whose
                // ownership the unit user namespace distrusts) out of
                // this identity-only check.
                format!(
                    "ssh -F /dev/null -i '{quoted}' -o IdentitiesOnly=yes -o BatchMode=yes{opts}"
                ),
            );
            ssh_check(
                vec![
                    "git".into(),
                    "ls-remote".into(),
                    "--exit-code".into(),
                    repository,
                    "HEAD".into(),
                ],
                "ssh-keyfile",
                &key_env,
                &landlock::LandlockPolicy::empty(),
            );
        }

        // Git checks ownership for both a checkout and a bare Cargo git database.
        let checkout = temp.child("git-checkout");
        let database = temp.child("cargo-git-db");
        for (path, bare) in [(&checkout, false), (&database, true)] {
            let mut init = Command::new("git");
            init.arg("init").arg("--quiet");
            if bare {
                init.arg("--bare");
            }
            assert!(init.arg(path).status().expect("git init").success());
            let args = if bare {
                vec![
                    "git".into(),
                    format!("--git-dir={}", path.display()),
                    "rev-parse".into(),
                    "--git-dir".into(),
                ]
            } else {
                vec![
                    "git".into(),
                    "-C".into(),
                    path.display().to_string(),
                    "rev-parse".into(),
                    "--git-dir".into(),
                ]
            };
            assert!(
                in_unit(args, plain_env.clone(), &plain_policy),
                "owner-created Git fixture must be safe inside the unit"
            );
            eprintln!(
                "git ownership {}: passed",
                if bare { "bare database" } else { "checkout" }
            );
        }

        // Landlock layer: errno-reporting workloads, plain shell against
        // the unit. 0 is delivered/connected; 13 is EACCES; 1 is EPERM.
        let connect_script = "import socket,sys\ns=socket.socket(socket.AF_UNIX)\ntry:\n s.connect(sys.argv[1]); print(0)\nexcept OSError as e:\n print(e.errno)";
        let abstract_connect_script = "import socket,sys\ns=socket.socket(socket.AF_UNIX)\ntry:\n s.connect(chr(0)+sys.argv[1]); print(0)\nexcept OSError as e:\n print(e.errno)";
        let kill_script =
            "import os,sys\ntry:\n os.kill(int(sys.argv[1]),0); print(0)\nexcept OSError as e:\n print(e.errno)";
        let errno_plain = |script: &str, arg: &str, env: &BTreeMap<String, String>| -> i32 {
            let output = Command::new("/usr/bin/python3")
                .env_clear()
                .envs(env)
                .args(["-c", script, arg])
                .output()
                .expect("plain probe");
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .unwrap_or(-1)
        };
        let errno_in_unit =
            |unit: &str, script: &str, arg: &str, env: &BTreeMap<String, String>| -> i32 {
                let argv = vec![
                    "/usr/bin/python3".to_string(),
                    "-c".to_string(),
                    script.to_string(),
                    arg.to_string(),
                ];
                let output = unit_output(temp.path(), unit, argv, env.clone(), &plain_policy);
                String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse()
                    .unwrap_or(-1)
            };
        // What the denied socket looks like from inside the unit, printed
        // as evidence for the errno checks below.
        let diag_script = "import os,sys,socket\nfor label,fn in (('stat-denied',lambda: os.stat(sys.argv[1])),('listdir',lambda: os.listdir(sys.argv[2]))):\n try:\n  print(label, fn())\n except OSError as e:\n  print(label, 'errno', e.errno)\nfor label,path in (('connect-alias',sys.argv[1]),('connect-deep',sys.argv[3])):\n s=socket.socket(socket.AF_UNIX)\n try:\n  s.connect(path); print(label, 'OK')\n except OSError as e:\n  print(label, 'errno', e.errno)\nprint('cwd', os.getcwd(), 'argv', sys.argv)";
        let diag = unit_output(
            temp.path(),
            "barge-run-probe-denied-diag",
            vec![
                "/usr/bin/python3".to_string(),
                "-c".to_string(),
                diag_script.to_string(),
                denied.display().to_string(),
                denied
                    .parent()
                    .expect("denied socket parent")
                    .display()
                    .to_string(),
                temp.path().join("denied.sock").display().to_string(),
            ],
            plain_env.clone(),
            &plain_policy,
        );
        eprintln!(
            "denied visibility in unit: {} stdout={} stderr={}",
            diag.status,
            String::from_utf8_lossy(&diag.stdout),
            String::from_utf8_lossy(&diag.stderr)
        );
        for (index, (label, path)) in [
            ("connect denied.sock", &denied),
            ("connect control.sock", &control),
            ("connect user bus", &bus),
        ]
        .iter()
        .enumerate()
        {
            let arg = path.display().to_string();
            let plain_errno = errno_plain(connect_script, &arg, &plain_env);
            let unit_errno = errno_in_unit(
                &format!("barge-run-probe-connect-{index}"),
                connect_script,
                &arg,
                &plain_env,
            );
            eprintln!("landlock {label}: plain errno {plain_errno}, unit errno {unit_errno}");
            assert_eq!(plain_errno, 0, "{label}: the plain-shell baseline");
            if *label == "connect denied.sock" {
                assert_eq!(unit_errno, 13, "{label}: Landlock must deny with EACCES");
            } else {
                assert_ne!(unit_errno, 0, "{label} must be refused inside the unit");
            }
        }
        // Abstract sockets: a listener created outside the domain. The
        // scope must deny the connect (EPERM) where the plain shell works.
        let mut abstract_listener = Command::new("/usr/bin/python3")
            .args([
                "-c",
                "import socket,time\ns=socket.socket(socket.AF_UNIX); s.bind(chr(0)+'barge-isolation-abstract'); s.listen(1); print('ready', flush=True); time.sleep(3600)",
            ])
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("abstract listener");
        {
            let stdout = abstract_listener
                .stdout
                .take()
                .expect("abstract listener stdout");
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            reader.read_line(&mut line).expect("abstract listener line");
            assert_eq!(line.trim(), "ready", "abstract listener did not bind");
        }
        let plain_errno = errno_plain(
            abstract_connect_script,
            "barge-isolation-abstract",
            &plain_env,
        );
        let unit_errno = errno_in_unit(
            "barge-run-probe-abstract",
            abstract_connect_script,
            "barge-isolation-abstract",
            &plain_env,
        );
        let _ = abstract_listener.kill();
        let _ = abstract_listener.wait();
        eprintln!(
            "landlock connect abstract socket: plain errno {plain_errno}, unit errno {unit_errno}"
        );
        assert_eq!(plain_errno, 0, "abstract connect: the plain-shell baseline");
        assert_eq!(unit_errno, 1, "abstract scope must deny with EPERM");
        // Signals: this test process stands in for barged.
        let barged_pid = std::process::id().to_string();
        let plain_errno = errno_plain(kill_script, &barged_pid, &plain_env);
        let unit_errno =
            errno_in_unit("barge-run-probe-kill", kill_script, &barged_pid, &plain_env);
        eprintln!("landlock kill(barged, 0): plain errno {plain_errno}, unit errno {unit_errno}");
        assert_eq!(plain_errno, 0, "kill: the plain-shell baseline");
        assert_eq!(unit_errno, 1, "signal scope must deny with EPERM");
        // Adversarial grants: a symlink at a trusted path is never
        // pinned, and a socket replaced after pinning loses its grant.
        let agent_link = short.child("agent-link.sock");
        std::os::unix::fs::symlink(&denied, &agent_link).expect("agent symlink");
        let mut trusted_link = trusted_plain.clone();
        trusted_link.insert(
            "SSH_AUTH_SOCK".to_string(),
            agent_link.display().to_string(),
        );
        let link_policy = landlock::policy_from_trusted(&trusted_link);
        assert!(
            !link_policy
                .sockets
                .iter()
                .any(|socket| socket.path == agent_link),
            "a symlinked trusted path must not be pinned: {link_policy:?}"
        );
        let output = unit_output(
            temp.path(),
            "barge-run-probe-symlink",
            vec![
                "/usr/bin/python3".to_string(),
                "-c".to_string(),
                connect_script.to_string(),
                agent_link.display().to_string(),
            ],
            plain_env.clone(),
            &link_policy,
        );
        let unit_errno: i32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(-1);
        eprintln!("landlock connect symlinked trusted socket: unit errno {unit_errno}");
        assert_eq!(unit_errno, 13, "symlinked trusted socket must be denied");
        let replaced = short.child("replaced.sock");
        let _original = UnixListener::bind(&replaced).expect("original socket");
        let mut trusted_replaced = trusted_plain.clone();
        trusted_replaced.insert("SSH_AUTH_SOCK".to_string(), replaced.display().to_string());
        let replaced_policy = landlock::policy_from_trusted(&trusted_replaced);
        assert!(
            replaced_policy
                .sockets
                .iter()
                .any(|socket| socket.path == replaced),
            "the original socket must be pinned: {replaced_policy:?}"
        );
        fs::remove_file(&replaced).expect("unlink original socket path");
        let _replacement = UnixListener::bind(&replaced).expect("replacement socket");
        let output = unit_output(
            temp.path(),
            "barge-run-probe-replaced",
            vec![
                "/usr/bin/python3".to_string(),
                "-c".to_string(),
                connect_script.to_string(),
                replaced.display().to_string(),
            ],
            plain_env.clone(),
            &replaced_policy,
        );
        let unit_errno: i32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(-1);
        eprintln!("landlock connect replaced pinned socket: unit errno {unit_errno}");
        assert_eq!(unit_errno, 13, "replaced pinned socket must be denied");

        // A small Cargo workspace build inside the unit. Two crates
        // built with -j 4 exercise rustc's jobserver (a pipe fd cargo
        // passes to rustc, not a unix socket).
        let find_on_path = |name: &str| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(name))
                    .find(|candidate| candidate.is_file())
            })
        };
        let cargo = find_on_path("cargo").expect("cargo on the host PATH");
        let project = temp.child("cargo-probe");
        for member in ["a", "b"] {
            fs::create_dir_all(project.join(member).join("src")).expect("cargo probe src");
        }
        fs::write(
            project.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        )
        .expect("cargo probe manifest");
        fs::write(
            project.join("a/Cargo.toml"),
            "[package]\nname = \"a-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("cargo probe a manifest");
        fs::write(
            project.join("b/Cargo.toml"),
            "[package]\nname = \"b-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na-probe = { path = \"../a\" }\n",
        )
        .expect("cargo probe b manifest");
        fs::write(
            project.join("a/src/lib.rs"),
            "pub fn answer() -> u32 { 42 }\n",
        )
        .expect("cargo probe a lib");
        fs::write(
            project.join("b/src/lib.rs"),
            "pub fn doubled() -> u32 { a_probe::answer() * 2 }\n",
        )
        .expect("cargo probe b lib");
        let mut cargo_env = ssh_env.clone();
        cargo_env.insert(
            "PATH".into(),
            std::env::var("PATH").expect("host PATH for cargo"),
        );
        if let Ok(tmpdir) = std::env::var("TMPDIR") {
            cargo_env.insert("TMPDIR".into(), tmpdir);
        }
        let output = unit_output(
            &project,
            "barge-run-probe-cargo",
            vec![
                cargo.display().to_string(),
                "build".into(),
                "--offline".into(),
                "-j".into(),
                "4".into(),
            ],
            cargo_env.clone(),
            &ssh_policy,
        );
        eprintln!("cargo build in unit: {}", output.status);
        eprintln!("{}", String::from_utf8_lossy(&output.stdout));
        eprintln!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(
            output.status.success(),
            "cargo build inside the unit failed"
        );
        // The same build through kache as RUSTC_WRAPPER, when present.
        // No kache socket is granted (its path is derived in a writable
        // cache directory), so this exercises kache daemonless or with
        // an in-run daemon.
        if let Some(kache) = find_on_path("kache") {
            let _ = fs::remove_dir_all(project.join("target"));
            let mut kache_env = cargo_env.clone();
            kache_env.insert("RUSTC_WRAPPER".into(), kache.display().to_string());
            let output = unit_output(
                &project,
                "barge-run-probe-kache",
                vec![
                    cargo.display().to_string(),
                    "build".into(),
                    "--offline".into(),
                    "-j".into(),
                    "4".into(),
                ],
                kache_env,
                &ssh_policy,
            );
            eprintln!("kache build in unit: {}", output.status);
            eprintln!("{}", String::from_utf8_lossy(&output.stdout));
            eprintln!("{}", String::from_utf8_lossy(&output.stderr));
            assert!(
                output.status.success(),
                "kache build inside the unit failed"
            );
        } else {
            eprintln!("kache build in unit: skipped (no kache on PATH)");
        }
        // Oxide driving the same project, when present.
        if let Some(oxide) = find_on_path("oxide") {
            let output = unit_output(
                &project,
                "barge-run-probe-oxide",
                vec![oxide.display().to_string(), "check".into()],
                cargo_env.clone(),
                &ssh_policy,
            );
            eprintln!("oxide check in unit: {}", output.status);
            eprintln!("{}", String::from_utf8_lossy(&output.stdout));
            eprintln!("{}", String::from_utf8_lossy(&output.stderr));
            // Known limitation, reproduced with the unit hide set alone
            // (no Landlock involved): oxide's session-broker startup
            // rejects the runtime directory once anything under it is
            // hidden, so oxide cannot drive builds from inside an
            // isolated unit. Cargo itself (above) works.
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains("session broker"),
                    "oxide failed for an unexpected reason: {stderr}"
                );
                eprintln!("oxide check in unit: known hide-set limitation (see above)");
            }
        } else {
            eprintln!("oxide check in unit: skipped (no oxide on PATH)");
        }
        // A container-runtime socket the trusted settings name
        // (`CONTAINER_HOST`) is granted; the workload environment here
        // does not name it, so only the grant makes the connect work.
        let podman_socket = short.child("podman.sock");
        let _podman = UnixListener::bind(&podman_socket).expect("podman socket");
        let mut trusted_podman = trusted_plain.clone();
        trusted_podman.insert(
            "CONTAINER_HOST".to_string(),
            format!("unix://{}", podman_socket.display()),
        );
        let podman_policy = landlock::policy_from_trusted(&trusted_podman);
        let output = unit_output(
            temp.path(),
            "barge-run-probe-podman",
            connect(&podman_socket),
            plain_env.clone(),
            &podman_policy,
        );
        eprintln!(
            "connect trusted CONTAINER_HOST socket in unit: {}",
            output.status
        );
        assert!(
            output.status.success(),
            "trusted CONTAINER_HOST socket must connect inside the unit"
        );

        eprintln!("| check | plain shell | unit |");
        eprintln!("| --- | --- | --- |");
        for (check, plain_ok, unit_ok) in &rows {
            let plain_cell = plain_ok.map_or("n/a".to_string(), |ok| ok.to_string());
            eprintln!("| {check} | {plain_cell} | {unit_ok} |");
        }

        // Each hidden check must succeed in a plain shell (proving the check can
        // see the path) and fail in the unit. The agent must succeed in the unit.
        // The /proc row is the exception: real barged is non-dumpable, so a
        // plain shell is denied too once that is set; assert both denials,
        // plus the while-dumpable baseline when it could be sampled.
        for (check, plain_ok, unit_ok) in rows {
            match check {
                "connect the forwarded SSH agent" => {
                    assert!(unit_ok, "{check} must succeed")
                }
                "read /proc/<barged>/root" => {
                    assert!(!unit_ok, "{check} must be refused inside the unit");
                    // SAFETY: geteuid takes no arguments and only reads this process's ids.
                    if unsafe { libc::geteuid() } == 0 {
                        eprintln!(
                            "{check}: running as root, CAP_SYS_PTRACE bypasses dumpable; plain-after denial not asserted (plain_after={proc_plain_after})"
                        );
                    } else {
                        assert!(
                            !proc_plain_after,
                            "{check}: non-dumpable must deny a plain same-uid shell too"
                        );
                    }
                    if dumpable_before {
                        assert_eq!(
                            plain_ok,
                            Some(true),
                            "{check}: the plain-shell baseline while dumpable"
                        );
                    }
                }
                _ => {
                    assert_eq!(plain_ok, Some(true), "{check}: the plain-shell baseline");
                    assert!(!unit_ok, "{check} must be refused inside the unit");
                }
            }
        }
    }

    #[test]
    fn refuses_work_dir_or_status_under_read_only_path() {
        let temp = barge::testing::TempDir::new("native-unit-ro-invalid").expect("temp dir");
        let host = HostEnv {
            home: temp.path().to_path_buf(),
            path: "/usr/bin:/bin".into(),
            user: "tester".into(),
            transient_units: true,
        };
        let ro = temp.child("mirrors");
        let env = BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]);
        let args = vec!["/bin/true".to_string()];
        let err = invocation(
            &host,
            &temp.child("runtime"),
            &temp.child("registry"),
            &PrivatePaths::default(),
            &[],
            std::slice::from_ref(&ro),
            "barge-run-ro-work",
            &ro.join("nested"),
            &temp.child("helper"),
            &temp.child("status"),
            &args,
            &env,
            &landlock::LandlockPolicy::empty(),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("read-only"), "{err}");

        let err = invocation(
            &host,
            &temp.child("runtime"),
            &temp.child("registry"),
            &PrivatePaths::default(),
            &[],
            &[PathBuf::from("relative/mirrors")],
            "barge-run-ro-rel",
            &temp.child("work"),
            &temp.child("helper"),
            &temp.child("status"),
            &args,
            &env,
            &landlock::LandlockPolicy::empty(),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// Check only the host prerequisites needed to run a Linux `runs.isolation: "unit"`
    /// test (Landlock ABI 9, `XDG_RUNTIME_DIR`, and a reachable systemd user manager).
    /// Returns `None` with a visible skip notice when a prerequisite is absent.
    /// Once these pass, any failure in `probe(...)` is an enforcement regression and
    /// must fail the test rather than skip.
    #[cfg(target_os = "linux")]
    fn require_linux_unit_prerequisites(host: &HostEnv) -> Option<PathBuf> {
        if !landlock::supported() {
            eprintln!("skipped: Landlock ABI 9 is unavailable on this kernel");
            return None;
        }
        let Ok(runtime) = runtime_dir() else {
            eprintln!("skipped: XDG_RUNTIME_DIR is unset (no systemd user manager)");
            return None;
        };
        let unit = unique_unit(&format!("{UNIT_PREFIX}prereq-"));
        let mut cmd = systemd_run(host, &runtime, &unit);
        cmd.args(["--", "/bin/true"]);
        match Invocation::new(cmd, "systemd user manager check", PROBE_TIMEOUT).output() {
            Ok(output) if output.status.success() => Some(runtime),
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                // A name clash means another run holds this unit; with
                // unique names that is a real collision (e.g. a leftover
                // from a reused PID), not a missing user manager. Fail
                // loudly instead of skipping, so a clash cannot hide a
                // skipped enforcement test.
                assert!(
                    !stderr.contains("already loaded") && !stderr.contains("already exists"),
                    "prerequisite unit {unit} clashed with an existing unit ({}): {}",
                    output.status,
                    stderr.trim()
                );
                eprintln!(
                    "skipped: systemd user manager is unavailable ({}): {}",
                    output.status,
                    stderr.trim()
                );
                None
            }
            Err(error) => {
                eprintln!("skipped: systemd-run is unavailable: {error}");
                None
            }
        }
    }

    /// Under Linux `runs.isolation: "unit"`, a native run can read from
    /// `barged/mirrors` (needed for Git alternates) but cannot write to it,
    /// and cannot see `barged/logs`.
    #[cfg(target_os = "linux")]
    #[test]
    fn native_unit_denies_mirror_writes_while_allowing_reads() {
        let host = HostEnv::from_process();
        let Some(runtime) = require_linux_unit_prerequisites(&host) else {
            return;
        };
        let temp = barge::testing::TempDir::new("native-unit-mirror-ro").expect("temp dir");
        let registry = temp.folder("registry").expect("registry dir");
        let private = PrivatePaths::default();
        probe(&host, &runtime, &registry, &private)
            .expect("systemd user manager must enforce hide and read-only isolation");
        let mirrors = temp.folder("mirrors").expect("mirrors dir");
        fs::write(mirrors.join("HEAD"), b"ref: refs/heads/main\n").expect("mirror file");
        let logs = temp.folder("logs").expect("logs dir");
        fs::write(logs.join("secret.log"), b"private log\n").expect("log file");
        let work = temp.folder("work").expect("work dir");
        let helper = crate::runs::exec::materialize_exec_helper(
            &work,
            &std::env::current_exe().expect("current exe"),
        )
        .expect("exec helper");
        let status = temp.child("status");
        let env = BTreeMap::from([("PATH".to_string(), host.path.clone())]);
        let script = format!(
            "set -e\n\
             cat '{m}/HEAD' >/dev/null\n\
             if true 2>/dev/null > '{m}/pwn'; then exit 10; fi\n\
             if [ -s '{l}/secret.log' ]; then exit 11; fi\n\
             exit 0\n",
            m = mirrors.display(),
            l = logs.display(),
        );
        let output = invocation(
            &host,
            &runtime,
            &registry,
            &private,
            std::slice::from_ref(&logs),
            std::slice::from_ref(&mirrors),
            &format!("barge-run-mirror-ro-{}", std::process::id()),
            &work,
            &helper,
            &status,
            &["/bin/sh".into(), "-c".into(), script],
            &env,
            &landlock::LandlockPolicy::empty(),
            Duration::from_secs(30),
        )
        .expect("invocation")
        .output()
        .expect("run unit");
        assert!(
            output.status.success(),
            "mirror read-only / logs hidden check failed: status={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!mirrors.join("pwn").exists());
    }

    /// Under Linux `runs.isolation: "unit"`, a phase's own pinned Git
    /// credential socket is reachable through Landlock while another phase's
    /// credential socket is denied with EACCES.
    #[cfg(target_os = "linux")]
    #[test]
    fn native_unit_allows_phase_credential_socket_and_refuses_other_phase_socket() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;

        use barge::run::RunPhase;
        use barge_machine::{ResolvedSecret, SecretPresentation};
        use zeroize::Zeroizing;

        use crate::runs::git_credentials::{self, PhaseSecrets};

        let host = HostEnv::from_process();
        let Some(runtime) = require_linux_unit_prerequisites(&host) else {
            return;
        };
        let temp = barge::testing::TempDir::new("native-unit-cred-relay").expect("temp dir");
        let short = temp.short_alias().expect("short alias");
        let registry = temp.folder("registry").expect("registry dir");
        let private = PrivatePaths::default();
        probe(&host, &runtime, &registry, &private)
            .expect("systemd user manager must enforce hide and read-only isolation");

        let build_a = short.child("a");
        let build_b = short.child("b");
        fs::create_dir_all(&build_a).expect("build_a");
        fs::create_dir_all(&build_b).expect("build_b");
        let audit: git_credentials::AuditLogger = Arc::new(|_line: &str| {});
        let secret_a = ResolvedSecret {
            name: "git_a".to_string(),
            phases: vec![RunPhase::Prepare],
            present: SecretPresentation::Git {
                host: "github.com".to_string(),
                paths: vec!["org/repo-a".to_string()],
            },
            value: Zeroizing::new("tok-phase-a".to_string()),
        };
        let secret_b = ResolvedSecret {
            name: "git_b".to_string(),
            phases: vec![RunPhase::Command],
            present: SecretPresentation::Git {
                host: "github.com".to_string(),
                paths: vec!["org/repo-b".to_string()],
            },
            value: Zeroizing::new("tok-phase-b".to_string()),
        };
        let phase_a = PhaseSecrets::prepare(
            "req-a",
            RunPhase::Prepare,
            &[secret_a],
            None,
            &build_a,
            None,
            Arc::clone(&audit),
        )
        .expect("phase a secrets");
        let phase_b = PhaseSecrets::prepare(
            "req-b",
            RunPhase::Command,
            &[secret_b],
            None,
            &build_b,
            None,
            audit,
        )
        .expect("phase b secrets");
        let sock_a = phase_a.cred_socket().expect("phase a socket");
        let sock_b = phase_b.cred_socket().expect("phase b socket");

        // Baseline: outside the unit, phase B's socket is live and serves its credential.
        {
            let mut stream = UnixStream::connect(sock_b).expect("baseline connect phase b");
            stream
                .write_all(b"protocol=https\nhost=github.com\npath=org/repo-b\n\n")
                .expect("write baseline request");
            stream
                .shutdown(std::net::Shutdown::Write)
                .expect("shutdown write");
            let mut reply = String::new();
            stream
                .read_to_string(&mut reply)
                .expect("read baseline reply");
            assert!(
                reply.contains("password=tok-phase-b"),
                "baseline phase b reply: {reply}"
            );
        }

        let mut policy = landlock::LandlockPolicy::empty();
        policy.allow_socket(sock_a).expect("pin phase a socket");

        let work = temp.folder("work").expect("work dir");
        let helper = crate::runs::exec::materialize_exec_helper(
            &work,
            &std::env::current_exe().expect("current exe"),
        )
        .expect("exec helper");
        let status = temp.child("status");
        let env = BTreeMap::from([("PATH".to_string(), host.path.clone())]);
        let check_eacces = if Path::new("/usr/bin/python3").exists() {
            format!(
                "errno=$(/usr/bin/python3 -c 'import socket,sys\ns=socket.socket(socket.AF_UNIX)\ntry:\n s.connect(sys.argv[1]); print(0)\nexcept OSError as e:\n print(e.errno)' '{sb}')\n\
                 if [ \"$errno\" != \"13\" ]; then echo \"expected EACCES (13) on phase b socket, got $errno\" >&2; exit 23; fi\n",
                sb = sock_b.display()
            )
        } else {
            String::new()
        };
        let script = format!(
            "set -e\n\
             out=$(printf 'protocol=https\\nhost=github.com\\npath=org/repo-a\\n\\n' | '{helper}' '{sub}' '{sa}' get)\n\
             case \"$out\" in\n\
               *password=tok-phase-a*) ;;\n\
               *) echo \"unexpected phase a output: $out\" >&2; exit 20 ;;\n\
             esac\n\
             set +e\n\
             other=$(printf 'protocol=https\\nhost=github.com\\npath=org/repo-b\\n\\n' | '{helper}' '{sub}' '{sb}' get)\n\
             rc=$?\n\
             set -e\n\
             if [ \"$rc\" -ne 1 ]; then echo \"expected phase b helper exit 1, got $rc (out=$other)\" >&2; exit 21; fi\n\
             case \"$other\" in\n\
               *tok-phase-b*) echo \"other phase socket leaked credential\" >&2; exit 22 ;;\n\
               *quit=1*) ;;\n\
               *) echo \"expected quit=1 from refused phase b helper, got: $other\" >&2; exit 22 ;;\n\
             esac\n\
             {check_eacces}\
             exit 0\n",
            helper = helper.display(),
            sub = git_credentials::GIT_CREDENTIAL_SUBCOMMAND,
            sa = sock_a.display(),
            sb = sock_b.display(),
        );
        let output = invocation(
            &host,
            &runtime,
            &registry,
            &private,
            &[],
            &[],
            &format!("barge-run-cred-relay-{}", std::process::id()),
            &work,
            &helper,
            &status,
            &["/bin/sh".into(), "-c".into(), script],
            &env,
            &policy,
            Duration::from_secs(30),
        )
        .expect("invocation")
        .output()
        .expect("run unit");
        assert!(
            output.status.success(),
            "credential socket isolation check failed: status={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
