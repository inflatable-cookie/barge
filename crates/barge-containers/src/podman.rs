//! Podman argument rendering, environment staging, and control operations.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::cli_support::{
    require_success, validate_argv, validate_image, validate_label, validate_name,
};
use crate::{ContainerFilter, ContainerSpec, Engine, Error, Invocation, Network};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
static CONTROL_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Optional transport through the systemd user manager, for clients whose
/// own service is sandboxed away from the rootless container runtime.
#[derive(Clone, Debug)]
pub struct Systemd {
    /// Prefix for short-lived control units. A named run uses its container
    /// name as the unit name.
    pub unit_prefix: String,
    /// Description prefix for attached runs.
    pub run_description: String,
}

/// A Podman subprocess adapter. It uses only locally available images and
/// starts commands without a terminal, input prompts, or registry access.
#[derive(Clone)]
pub struct Podman {
    host_env: BTreeMap<OsString, OsString>,
    systemd: Option<Systemd>,
}

impl std::fmt::Debug for Podman {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Podman").finish_non_exhaustive()
    }
}

impl Podman {
    /// Capture the host environment required by rootless Podman from the
    /// current process.
    pub fn from_process() -> Self {
        Self::new(
            &std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
            &std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            &std::env::var_os("USER").unwrap_or_default(),
        )
    }

    /// Use explicit host identity and search path. Rootless storage, session
    /// bus and remote Podman connection settings come from the process.
    pub fn new(home: &Path, path: &OsStr, user: &OsStr) -> Self {
        let mut host_env = BTreeMap::from([
            (OsString::from("HOME"), home.as_os_str().to_owned()),
            (OsString::from("PATH"), path.to_owned()),
            (OsString::from("USER"), user.to_owned()),
        ]);
        for key in [
            "XDG_RUNTIME_DIR",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "DBUS_SESSION_BUS_ADDRESS",
            "CONTAINER_HOST",
            "CONTAINER_SSHKEY",
        ] {
            if let Some(value) = std::env::var_os(key).filter(|v| !v.is_empty()) {
                host_env.insert(OsString::from(key), value);
            }
        }
        Self {
            host_env,
            systemd: None,
        }
    }

    /// Launch Podman through transient systemd user units.
    pub fn with_systemd(mut self, settings: Systemd) -> Self {
        self.systemd = Some(settings);
        self
    }

    /// Whether one environment entry can round-trip through Podman's
    /// line-oriented env file. Consumers with a separate workload launcher
    /// can use that launcher to carry entries the file cannot represent.
    pub fn env_file_supports(key: &str, value: &str) -> bool {
        crate::cli_support::env_file_supports(key, value)
    }

    /// Check host access without starting a container.
    pub fn version(&self) -> Result<(), Error> {
        self.control_status("podman version", ["--version"])
    }

    fn launch(
        &self,
        podman: Command,
        unit: Option<&str>,
        description: &str,
        timeout: Duration,
    ) -> Command {
        let mut command = if let Some(settings) = &self.systemd {
            let mut command = Command::new("systemd-run");
            let generated;
            let unit = match unit {
                Some(name) => name,
                None => {
                    let seq = CONTROL_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                    generated = format!("{}ctl-{}-{seq}", settings.unit_prefix, std::process::id());
                    &generated
                }
            };
            let unit_timeout = timeout.saturating_add(STOP_TIMEOUT);
            command
                .args([
                    "--user",
                    "--quiet",
                    "--collect",
                    "--wait",
                    "--pipe",
                    "--no-ask-password",
                ])
                .arg("--property=KillMode=mixed")
                .arg(format!("--unit={unit}"))
                .arg(format!("--description={description}"))
                .arg(format!(
                    "--property=TimeoutStopSec={}s",
                    STOP_TIMEOUT.as_secs()
                ));
            if timeout != Duration::MAX {
                command.arg(format!(
                    "--property=RuntimeMaxSec={}ms",
                    unit_timeout.as_millis()
                ));
            }
            for key in self.host_env.keys() {
                let mut flag = OsString::from("--setenv=");
                flag.push(key);
                command.arg(flag);
            }
            command
                .args(["--setenv=SSH_ASKPASS_REQUIRE=never", "--"])
                .arg(podman.get_program())
                .args(podman.get_args().map(systemd_argument));
            command
        } else {
            podman
        };
        command
            .env_clear()
            .envs(&self.host_env)
            .env("SSH_ASKPASS_REQUIRE", "never");
        command
    }

    fn control<const N: usize>(
        &self,
        operation: &'static str,
        args: [&str; N],
        timeout: Duration,
    ) -> Invocation {
        let mut command = Command::new("podman");
        command.args(args);
        let command = self.launch(command, None, operation, timeout);
        Invocation::new(command, operation, timeout)
    }

    fn control_status<const N: usize>(
        &self,
        operation: &'static str,
        args: [&str; N],
    ) -> Result<(), Error> {
        let status = self.control(operation, args, CONTROL_TIMEOUT).status()?;
        require_success(operation, status)
    }

    fn control_stdout<const N: usize>(
        &self,
        operation: &'static str,
        args: [&str; N],
        timeout: Duration,
    ) -> Result<String, Error> {
        let output = self.control(operation, args, timeout).capture(false)?;
        require_success(operation, output.status)?;
        String::from_utf8(output.stdout).map_err(|_| Error::InvalidOutput("invalid engine output"))
    }

    /// Prepare a run that reads a private input file through container stdin.
    /// The workload launcher owns the file format. This mode requires an
    /// empty spec environment because Podman's env file also uses stdin.
    pub fn run_with_input(
        &self,
        spec: &ContainerSpec,
        timeout: Duration,
        input: File,
    ) -> Result<Invocation, Error> {
        if !spec.env.0.is_empty() {
            return Err(Error::InvalidSpec(
                "container input and an env file both need stdin",
            ));
        }
        self.prepare_run(spec, timeout, Some(input), None)
    }

    /// Prepare a service on an isolated bridge with loopback-only, ephemeral
    /// TCP port publications. The caller owns its lifetime and cleanup.
    pub fn run_service(
        &self,
        spec: &ContainerSpec,
        ports: &[u16],
        input: Option<File>,
    ) -> Result<Invocation, Error> {
        if spec.network != Network::Default || ports.contains(&0) {
            return Err(Error::InvalidSpec(
                "service ports require an isolated network and nonzero TCP ports",
            ));
        }
        if input.is_some() && !spec.env.0.is_empty() {
            return Err(Error::InvalidSpec(
                "container input and an env file both need stdin",
            ));
        }
        self.prepare_run(spec, Duration::MAX, input, Some(ports))
    }

    /// Read Podman's published port table for a named container.
    pub fn published_ports(&self, name: &str) -> Result<String, Error> {
        validate_name(name)?;
        self.control_stdout("podman port", ["port", name], Duration::from_secs(2))
    }

    /// Whether Podman reports that the named container is running.
    pub fn container_running(&self, name: &str) -> Result<bool, Error> {
        validate_name(name)?;
        let running = self.control_stdout(
            "podman container inspect",
            [
                "container",
                "inspect",
                "--format",
                "{{.State.Running}}",
                name,
            ],
            Duration::from_secs(2),
        )?;
        Ok(running.trim() == "true")
    }

    fn prepare_run(
        &self,
        spec: &ContainerSpec,
        timeout: Duration,
        input: Option<File>,
        loopback_ports: Option<&[u16]>,
    ) -> Result<Invocation, Error> {
        crate::cli_support::validate_image(spec.image.as_str())?;
        if let Some(name) = spec.name.as_deref() {
            crate::cli_support::validate_name(name)?;
        }
        crate::cli_support::validate_argv(&spec.argv)?;
        if let Some(user) = spec.user.as_deref() {
            if user.is_empty() || user.contains('\0') {
                return Err(Error::InvalidSpec("invalid container user"));
            }
        }
        if let Some(workdir) = spec.workdir.as_deref() {
            if workdir.as_os_str().is_empty() || workdir.as_os_str().as_bytes().contains(&0) {
                return Err(Error::InvalidSpec("invalid container workdir"));
            }
        }
        for (key, value) in &spec.labels {
            crate::cli_support::validate_label(key, value)?;
        }
        let rendered_mounts: Vec<OsString> = spec
            .mounts
            .iter()
            .map(|mount| {
                crate::mount_spec::MountSpec::try_from(mount)
                    .map(|parsed| parsed.render_volume_flag())
                    .map_err(|_| Error::InvalidSpec("invalid container mount specification"))
            })
            .collect::<Result<_, _>>()?;

        let operation = "podman run";
        let description = match (&self.systemd, &spec.name) {
            (Some(systemd), Some(name)) => format!("{}{name}", systemd.run_description),
            _ => operation.to_owned(),
        };
        let mut command = Command::new("podman");
        command.arg("run");
        if spec.remove_on_exit {
            command.arg("--rm");
        }
        if spec.init {
            command.arg("--init");
        }
        if spec.keep_host_ids {
            command.arg("--userns=keep-id");
        }
        match spec.network {
            Network::Default => {}
            Network::Host => {
                command.arg("--network=host");
            }
            Network::None => {
                command.arg("--network=none");
            }
        }
        if let Some(ports) = loopback_ports {
            command.arg("--network=bridge");
            for port in ports {
                command.arg(format!("--publish=127.0.0.1::{port}/tcp"));
            }
        }
        if spec.disable_selinux_labels {
            command.arg("--security-opt=label=disable");
        }
        if spec.clear_entrypoint {
            command.arg("--entrypoint=");
        }
        if let Some(name) = &spec.name {
            command.args(["--name", name]);
        }
        if let Some(path) = &spec.workdir {
            command.arg("--workdir").arg(path);
        }
        if let Some(user) = &spec.user {
            command.args(["--user", user]);
        }
        for (key, value) in &spec.labels {
            command.arg(format!("--label={key}={value}"));
        }
        if let Some(bytes) = spec.limits.memory_bytes {
            command.arg(format!("--memory={bytes}b"));
        }
        if let Some(percent) = spec.limits.cpu_percent {
            command.arg(format!("--cpus={}.{:02}", percent / 100, percent % 100));
        }
        if let Some(processes) = spec.limits.processes {
            command.arg(format!("--pids-limit={processes}"));
        }
        for mount in rendered_mounts {
            command.arg("--volume").arg(mount);
        }
        // The client deadline also covers engine startup. Conmon limits the
        // container separately if the client is killed before it can stop it.
        command.arg("--pull=never");
        if timeout != Duration::MAX {
            let seconds = timeout.as_secs().saturating_add(1).min(i32::MAX as u64);
            command.arg(format!("--timeout={seconds}"));
        }
        let input = if input.is_some() {
            command.arg("--interactive");
            input
        } else if !spec.env.0.is_empty() {
            command.args(["--env-file", "/dev/stdin"]);
            Some(crate::cli_support::stage_env_file(&spec.env)?)
        } else {
            None
        };
        command.arg(&spec.image).args(&spec.argv);
        let command = self.launch(command, spec.name.as_deref(), &description, timeout);
        Ok(Invocation::new(command, operation, timeout).with_input(input))
    }
}

// Escape expansion by the unit manager before it execs Podman. Doubling a
// dollar sign preserves it even on systemd releases without an expansion flag.
fn systemd_argument(argument: &OsStr) -> Cow<'_, OsStr> {
    let bytes = argument.as_bytes();
    if !bytes.contains(&b'$') {
        return Cow::Borrowed(argument);
    }
    let mut escaped = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        if byte == b'$' {
            escaped.push(byte);
        }
        escaped.push(byte);
    }
    Cow::Owned(OsString::from_vec(escaped))
}

impl Engine for Podman {
    fn run(&self, spec: &ContainerSpec, timeout: Duration) -> Result<Invocation, Error> {
        self.prepare_run(spec, timeout, None, None)
    }

    fn exec(&self, name: &str, argv: &[OsString], timeout: Duration) -> Result<Invocation, Error> {
        validate_name(name)?;
        if argv.is_empty() {
            return Err(Error::InvalidSpec("exec needs a command"));
        }
        validate_argv(argv)?;
        let operation = "podman exec";
        let mut command = Command::new("podman");
        command.args(["exec", name]).args(argv);
        let command = self.launch(command, None, operation, timeout);
        Ok(Invocation::new(command, operation, timeout))
    }

    fn wait(&self, name: &str, timeout: Duration) -> Result<i32, Error> {
        validate_name(name)?;
        self.control_stdout("podman wait", ["wait", name], timeout)?
            .trim()
            .parse()
            .map_err(|_| Error::InvalidOutput("Podman did not report a container exit code"))
    }

    fn stop(&self, name: &str, grace_secs: u32) -> Result<(), Error> {
        validate_name(name)?;
        let operation = "podman stop";
        let timeout = CONTROL_TIMEOUT.saturating_add(Duration::from_secs(grace_secs.into()));
        let status = self
            .control(
                operation,
                ["stop", "--time", &grace_secs.to_string(), name],
                timeout,
            )
            .status()?;
        require_success(operation, status)
    }

    fn kill(&self, name: &str) -> Result<(), Error> {
        validate_name(name)?;
        self.control_status("podman kill", ["kill", name])
    }

    fn remove(&self, name: &str) -> Result<(), Error> {
        validate_name(name)?;
        self.control_status("podman rm", ["rm", "--force", name])
    }

    fn list(&self, filter: ContainerFilter<'_>) -> Result<Vec<String>, Error> {
        let expression = match filter {
            ContainerFilter::Name(name) => {
                validate_name(name)?;
                // A dot is legal in a name and is special in Podman's regexp.
                format!("name=^{}$", name.replace('.', "\\."))
            }
            ContainerFilter::Label { key, value } => {
                validate_label(key, value)?;
                format!("label={key}={value}")
            }
        };
        Ok(self
            .control_stdout(
                "podman ps",
                [
                    "ps",
                    "--all",
                    "--filter",
                    &expression,
                    "--format",
                    "{{.Names}}",
                ],
                CONTROL_TIMEOUT,
            )?
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn image_exists(&self, image: &str) -> Result<bool, Error> {
        validate_image(image)?;
        let operation = "podman image exists";
        let status = self
            .control(operation, ["image", "exists", image], CONTROL_TIMEOUT)
            .status()?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(Error::failed(operation, status)),
        }
    }

    fn image_id(&self, image: &str) -> Result<String, Error> {
        validate_image(image)?;
        self.control_stdout(
            "podman image inspect",
            ["image", "inspect", "--format", "{{.Id}}", image],
            CONTROL_TIMEOUT,
        )?
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .ok_or(Error::InvalidOutput("Podman did not report an image ID"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_uses_ephemeral_loopback_ports_and_has_no_wall_clock_limit() {
        let engine = Podman::from_process().with_systemd(Systemd {
            unit_prefix: "barge-run-".into(),
            run_description: "barge run ".into(),
        });
        let spec = ContainerSpec {
            image: "local/test".into(),
            name: Some("barge-run-cmd-service".into()),
            argv: vec!["/bin/true".into()],
            ..ContainerSpec::default()
        };
        let invocation = engine.run_service(&spec, &[4173, 9000], None).unwrap();
        let args: Vec<_> = invocation
            .arguments()
            .map(|arg| arg.to_string_lossy())
            .collect();
        for flag in [
            "--network=bridge",
            "--publish=127.0.0.1::4173/tcp",
            "--publish=127.0.0.1::9000/tcp",
        ] {
            assert!(args.iter().any(|arg| arg == flag));
        }
        assert!(args
            .iter()
            .all(|arg| !arg.starts_with("--timeout=") && !arg.contains("RuntimeMaxSec")));
    }

    #[test]
    fn systemd_units_are_distinct_bounded_and_carry_only_environment_names() {
        let settings = Systemd {
            unit_prefix: "barge-run-".into(),
            run_description: "barge run ".into(),
        };
        let mut engine = Podman::new(
            Path::new("/home/barge"),
            "/usr/bin".as_ref(),
            "barge".as_ref(),
        )
        .with_systemd(settings);
        engine
            .host_env
            .insert("CONTAINER_HOST".into(), "fixture-host-value".into());
        let first = engine.control("first", ["ps"], CONTROL_TIMEOUT);
        let second = engine.control("second", ["ps"], CONTROL_TIMEOUT);
        let unit = |call: &Invocation| {
            call.arguments()
                .map(|arg| arg.to_string_lossy())
                .find(|arg| arg.starts_with("--unit="))
                .expect("unit flag")
                .into_owned()
        };
        assert!(unit(&first).starts_with(&format!("--unit=barge-run-ctl-{}-", std::process::id())));
        assert_ne!(unit(&first), unit(&second));

        let spec = ContainerSpec {
            image: "local/test".into(),
            name: Some("barge-run-cmd-run_42".into()),
            argv: ["/bin/echo", "${CONTAINER_HOST}", "$$"]
                .map(Into::into)
                .to_vec(),
            ..ContainerSpec::default()
        };
        let run = engine.run(&spec, Duration::from_secs(10)).unwrap();
        assert_eq!(run.program(), "systemd-run");
        let argv: Vec<_> = run.arguments().collect();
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
            "--property=RuntimeMaxSec=25000ms",
            "--setenv=CONTAINER_HOST",
            "--setenv=PATH",
        ] {
            assert!(
                argv.iter().any(|arg| *arg == expected),
                "missing {expected}"
            );
        }
        assert!(argv.windows(2).any(|pair| pair == ["--", "podman"]));
        assert!(argv.ends_with(&[
            OsStr::new("/bin/echo"),
            OsStr::new("$${CONTAINER_HOST}"),
            OsStr::new("$$$$"),
        ]));
        let args = format!("{argv:?}");
        for excluded in [
            "fixture-host-value",
            "Protect",
            "Private",
            "NoNewPrivileges",
            "RestrictNamespaces",
            "SystemCallFilter",
        ] {
            assert!(!args.contains(excluded), "{args}");
        }
    }
}
