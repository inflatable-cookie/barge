//! Docker engine adapter implementing [`crate::Engine`] with private env-file
//! delivery, optional context/host targeting, and structured inspect/list helpers.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::backend::{DockerTarget, EngineAbsence, EngineCapabilities, EngineKind};
use crate::cli_support::{
    append_oci_run_flags, env_file_supports, filter_expression, has_nul,
    parse_first_non_empty_line, parse_non_empty_lines, require_success, validate_argv,
    validate_image, validate_name, CONTROL_TIMEOUT,
};
use crate::parse::{
    parse_container_rows, parse_inspected_container, parse_inspected_containers, ContainerRow,
    InspectMode, InspectedContainer, PS_ROW_FORMAT,
};
use crate::{ContainerFilter, ContainerSpec, Engine, Error, Invocation};

/// A Docker CLI subprocess adapter.
///
/// Runs non-interactively with `--pull=never`, delivers workload environment
/// variables through an unnamed `--env-file /dev/stdin` descriptor (K12), and
/// enforces bounded deadlines via [`Invocation`].
#[derive(Clone)]
pub struct Docker {
    program: PathBuf,
    target: Option<DockerTarget>,
    host_env: Option<BTreeMap<OsString, OsString>>,
}

impl fmt::Debug for Docker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Docker")
            .field("program", &self.program)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl Default for Docker {
    fn default() -> Self {
        Self::new()
    }
}

impl Docker {
    /// Create an adapter invoking `"docker"` on `PATH` with the default context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            program: PathBuf::from("docker"),
            target: None,
            host_env: None,
        }
    }

    /// Override the `docker` executable path.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.program = program.into();
        self
    }

    /// Target a named Docker CLI context (`--context <name>`).
    #[must_use]
    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.target = Some(DockerTarget::Context(context.into()));
        self
    }

    /// Target an explicit Docker daemon endpoint (`--host <endpoint>`).
    #[must_use]
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.target = Some(DockerTarget::Host(host.into()));
        self
    }

    /// Target a decoded [`DockerTarget`].
    #[must_use]
    pub fn with_target(mut self, target: DockerTarget) -> Self {
        self.target = Some(target);
        self
    }

    /// Replace the inherited subprocess environment with an explicit map.
    /// `SSH_ASKPASS_REQUIRE=never` is still enforced.
    #[must_use]
    pub fn with_env(mut self, env: BTreeMap<OsString, OsString>) -> Self {
        self.host_env = Some(env);
        self
    }

    /// The configured executable path.
    #[must_use]
    pub fn program(&self) -> &OsStr {
        self.program.as_os_str()
    }

    /// The configured Docker context or host endpoint, if any.
    #[must_use]
    pub fn target(&self) -> Option<&DockerTarget> {
        self.target.as_ref()
    }

    /// Static capability descriptor for the Docker adapter.
    #[must_use]
    pub const fn capabilities() -> EngineCapabilities {
        EngineKind::Docker.capabilities()
    }

    /// Whether one environment entry can round-trip through Docker's
    /// line-oriented `--env-file`.
    #[must_use]
    pub fn env_file_supports(key: &str, value: &str) -> bool {
        env_file_supports(key, value)
    }

    /// Check CLI availability without starting a container.
    ///
    /// # Errors
    /// Returns [`Error`] if `docker --version` cannot run or exits non-zero.
    pub fn version(&self) -> Result<(), Error> {
        self.control_status("docker version", ["--version"])
    }

    /// Inspect one container and parse its canonical identity and labels.
    ///
    /// # Errors
    /// Returns [`Error`] if the container name is invalid, `docker inspect`
    /// fails, or the JSON cannot be parsed.
    pub fn inspect(&self, name: &str) -> Result<InspectedContainer, Error> {
        validate_name(name)?;
        let stdout = self.control_stdout(
            "docker inspect",
            ["inspect", "--type", "container", name],
            CONTROL_TIMEOUT,
        )?;
        parse_inspected_container(&stdout, InspectMode::Standard).map_err(|_| {
            Error::InvalidOutput("Docker returned an invalid container inspect payload")
        })
    }

    /// Inspect multiple containers in a single `docker inspect` call.
    ///
    /// # Errors
    /// Returns [`Error`] if any name is invalid, `docker inspect` fails, or the
    /// JSON cannot be parsed.
    pub fn inspect_many(&self, names: &[&str]) -> Result<Vec<InspectedContainer>, Error> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        for name in names {
            validate_name(name)?;
        }
        let mut command = self.base_command()?;
        command.args(["inspect", "--type", "container"]).args(names);
        let output = Invocation::new(command, "docker inspect", CONTROL_TIMEOUT).capture(false)?;
        require_success("docker inspect", output.status)?;
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid engine output"))?;
        parse_inspected_containers(&stdout, InspectMode::Standard).map_err(|_| {
            Error::InvalidOutput("Docker returned an invalid container inspect payload")
        })
    }

    /// List containers matching `filter` with structured status, ports, and
    /// Compose metadata rows.
    ///
    /// # Errors
    /// Returns [`Error`] if the filter is invalid, `docker ps` fails, or a row
    /// cannot be parsed.
    pub fn list_rows(&self, filter: ContainerFilter<'_>) -> Result<Vec<ContainerRow>, Error> {
        let expression = filter_expression(filter)?;
        let stdout = self.control_stdout(
            "docker ps",
            [
                "ps",
                "--all",
                "--no-trunc",
                "--filter",
                &expression,
                "--format",
                PS_ROW_FORMAT,
            ],
            CONTROL_TIMEOUT,
        )?;
        parse_container_rows(&stdout)
            .map_err(|_| Error::InvalidOutput("Docker returned an invalid container listing row"))
    }

    pub(crate) fn base_command(&self) -> Result<Command, Error> {
        if self.program.as_os_str().is_empty() || has_nul(self.program.as_os_str()) {
            return Err(Error::InvalidSpec("invalid Docker executable path"));
        }
        let mut command = Command::new(&self.program);
        if let Some(target) = &self.target {
            let [flag, value] = target.cli_args();
            if value.is_empty() || value.contains('\0') {
                return Err(Error::InvalidSpec("invalid Docker target"));
            }
            command.args([flag, value]);
        }
        if let Some(env) = &self.host_env {
            command.env_clear().envs(env);
        }
        command.env("SSH_ASKPASS_REQUIRE", "never");
        Ok(command)
    }

    fn control<const N: usize>(
        &self,
        operation: &'static str,
        args: [&str; N],
        timeout: Duration,
    ) -> Result<Invocation, Error> {
        let mut command = self.base_command()?;
        command.args(args);
        Ok(Invocation::new(command, operation, timeout))
    }

    fn control_status<const N: usize>(
        &self,
        operation: &'static str,
        args: [&str; N],
    ) -> Result<(), Error> {
        let status = self.control(operation, args, CONTROL_TIMEOUT)?.status()?;
        require_success(operation, status)
    }

    fn control_stdout<const N: usize>(
        &self,
        operation: &'static str,
        args: [&str; N],
        timeout: Duration,
    ) -> Result<String, Error> {
        let output = self.control(operation, args, timeout)?.capture(false)?;
        require_success(operation, output.status)?;
        String::from_utf8(output.stdout).map_err(|_| Error::InvalidOutput("invalid engine output"))
    }
}

impl Engine for Docker {
    fn run(&self, spec: &ContainerSpec, timeout: Duration) -> Result<Invocation, Error> {
        if spec.keep_host_ids {
            return Err(Error::InvalidSpec("Docker does not support keep_host_ids"));
        }
        let mut command = self.base_command()?;
        let input = append_oci_run_flags(&mut command, spec)?;
        Ok(Invocation::new(command, "docker run", timeout).with_input(input))
    }

    fn exec(&self, name: &str, argv: &[OsString], timeout: Duration) -> Result<Invocation, Error> {
        validate_name(name)?;
        if argv.is_empty() {
            return Err(Error::InvalidSpec("exec needs a command"));
        }
        validate_argv(argv)?;
        let mut command = self.base_command()?;
        command.args(["exec", name]).args(argv);
        Ok(Invocation::new(command, "docker exec", timeout))
    }

    fn wait(&self, name: &str, timeout: Duration) -> Result<i32, Error> {
        validate_name(name)?;
        self.control_stdout("docker wait", ["wait", name], timeout)?
            .trim()
            .parse()
            .map_err(|_| Error::InvalidOutput("Docker did not report a container exit code"))
    }

    fn stop(&self, name: &str, grace_secs: u32) -> Result<(), Error> {
        validate_name(name)?;
        let operation = "docker stop";
        let timeout = CONTROL_TIMEOUT.saturating_add(Duration::from_secs(u64::from(grace_secs)));
        let status = self
            .control(
                operation,
                ["stop", "--time", &grace_secs.to_string(), name],
                timeout,
            )?
            .status()?;
        require_success(operation, status)
    }

    fn kill(&self, name: &str) -> Result<(), Error> {
        validate_name(name)?;
        self.control_status("docker kill", ["kill", name])
    }

    fn remove(&self, name: &str) -> Result<(), Error> {
        validate_name(name)?;
        self.control_status("docker rm", ["rm", "--force", name])
    }

    fn list(&self, filter: ContainerFilter<'_>) -> Result<Vec<String>, Error> {
        let expression = filter_expression(filter)?;
        let stdout = self.control_stdout(
            "docker ps",
            [
                "ps",
                "--all",
                "--filter",
                &expression,
                "--format",
                "{{.Names}}",
            ],
            CONTROL_TIMEOUT,
        )?;
        Ok(parse_non_empty_lines(&stdout))
    }

    fn image_exists(&self, image: &str) -> Result<bool, Error> {
        validate_image(image)?;
        let operation = "docker image inspect";
        // Docker has no `image exists` subcommand; `image inspect` exits 0 when
        // present and 1 when absent. Still fail when the daemon itself is down.
        let output = self
            .control(operation, ["image", "inspect", image], CONTROL_TIMEOUT)?
            .output()?;
        if output.status.success() {
            return Ok(true);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if EngineAbsence::observed_in(&stdout, &stderr).is_some() {
            return Err(Error::Failed {
                operation,
                status: output.status,
            });
        }
        match output.status.code() {
            Some(1) => Ok(false),
            _ => Err(Error::Failed {
                operation,
                status: output.status,
            }),
        }
    }

    fn image_id(&self, image: &str) -> Result<String, Error> {
        validate_image(image)?;
        let stdout = self.control_stdout(
            "docker image inspect",
            ["image", "inspect", "--format", "{{.Id}}", image],
            CONTROL_TIMEOUT,
        )?;
        parse_first_non_empty_line(&stdout, "Docker did not report an image ID")
    }
}
