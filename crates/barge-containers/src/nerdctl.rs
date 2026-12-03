//! nerdctl engine adapter implementing [`crate::Engine`] for both direct
//! `nerdctl` and Colima-backed `colima nerdctl --profile <name> -- ...`.
//!
//! Preserves nerdctl 2.3.1 workarounds until nerdctl >= 2.3.2 is universal:
//! - containerd's 4096-byte single-label limit on `nerdctl/mounts` (chunked
//!   starting in nerdctl 2.3.2),
//! - created-but-never-started container `inspect` payloads reporting an empty
//!   `State.Status` (handled via [`InspectMode::AllowNerdctlNeverStarted`]).

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::backend::{EngineAbsence, EngineCapabilities, EngineKind};
use crate::cli_support::{
    append_oci_run_flags, env_file_supports, filter_expression, has_nul,
    parse_first_non_empty_line, parse_non_empty_lines, require_success, validate_argv,
    validate_image, validate_name, CONTROL_TIMEOUT,
};
use crate::colima::{validate_profile_name, Colima};
use crate::mount_spec::{MountSource, MountSpec};
use crate::parse::{
    parse_container_rows, parse_inspected_container, parse_inspected_containers, ContainerRow,
    InspectMode, InspectedContainer, PS_ROW_FORMAT,
};
use crate::{ContainerFilter, ContainerSpec, Engine, Error, Invocation};

/// containerd refuses one label when `len(key) + len(value)` exceeds 4096 bytes
/// (`pkg/labels.Validate`). nerdctl up to 2.3.1 serializes every mount row into
/// a single `nerdctl/mounts` label; nerdctl 2.3.2 and later chunk it.
pub const CONTAINERD_LABEL_MAX_BYTES: usize = 4096;

/// Conservative preflight budget for the `nerdctl/mounts` label on nerdctl
/// <= 2.3.1, leaving headroom below [`CONTAINERD_LABEL_MAX_BYTES`].
pub const NERDCTL_MOUNTS_LABEL_BUDGET_BYTES: usize = 3900;

/// Label key nerdctl <= 2.3.1 writes its JSON mount array under.
const NERDCTL_MOUNTS_LABEL_KEY: &str = "nerdctl/mounts";

/// nerdctl 2.3.1 stores named volume data under
/// `/var/lib/nerdctl/<8-hex-socket-hash>/volumes/default/<name>/_data`.
const NERDCTL_VOLUME_PATH_PREFIX_LEN: usize =
    "/var/lib/nerdctl/00000000/volumes/default//_data".len();

/// Return `true` when an estimated `nerdctl/mounts` label size (key + value)
/// stays within the conservative nerdctl <= 2.3.1 preflight budget.
#[must_use]
pub const fn nerdctl_mounts_label_fits(estimated_bytes: usize) -> bool {
    estimated_bytes <= NERDCTL_MOUNTS_LABEL_BUDGET_BYTES
}

/// Estimate the `nerdctl/mounts` label byte length (key plus compact JSON
/// value) for a slice of [`MountSpec`] entries on nerdctl <= 2.3.1.
///
/// Use [`nerdctl_mounts_label_fits`] to check whether the estimate fits safely
/// below containerd's 4096-byte per-label ceiling before invoking `nerdctl`.
#[must_use]
pub fn estimate_mount_specs_label_bytes(mounts: &[MountSpec]) -> usize {
    if mounts.is_empty() {
        return 0;
    }
    let mut total = NERDCTL_MOUNTS_LABEL_KEY.len() + 2; // `[` and `]`
    for (index, mount) in mounts.iter().enumerate() {
        if index > 0 {
            total += 1; // `,`
        }
        let dest_len = mount.target().as_os_str().as_encoded_bytes().len();
        let rw_len = if mount.is_read_only() { 5 } else { 4 }; // "false" vs "true"
        total += match mount.source() {
            MountSource::Bind(path) => {
                // {"Type":"bind","Source":"...","Destination":"...","RW":true}
                let src_len = path.as_os_str().as_encoded_bytes().len();
                r#"{"Type":"bind","Source":"","Destination":"","RW":}"#.len()
                    + src_len
                    + dest_len
                    + rw_len
            }
            MountSource::Volume(name) => {
                // {"Type":"volume","Name":"...","Source":"/var/lib/nerdctl/<8>/volumes/default/<name>/_data","Destination":"...","RW":true}
                // Named volumes pay their platform name twice (in Name and Source).
                let name_len = name.len();
                r#"{"Type":"volume","Name":"","Source":"","Destination":"","RW":}"#.len()
                    + name_len
                    + NERDCTL_VOLUME_PATH_PREFIX_LEN
                    + name_len
                    + dest_len
                    + rw_len
            }
        };
    }
    total
}

#[derive(Clone)]
enum NerdctlTransport {
    Direct {
        program: PathBuf,
        namespace: Option<String>,
        address: Option<String>,
        host_env: Option<BTreeMap<OsString, OsString>>,
    },
    Colima {
        colima: Box<Colima>,
        profile: String,
    },
}

/// A `nerdctl` subprocess adapter supporting both direct `nerdctl` and
/// Colima-backed `colima nerdctl --profile <name> -- ...`.
///
/// Workload environment variables are delivered over an unnamed
/// `--env-file /dev/stdin` descriptor (K12), which avoids exposing secret
/// values in argv and avoids depending on host temp paths being shared into a
/// Colima VM.
#[derive(Clone)]
pub struct Nerdctl {
    transport: NerdctlTransport,
}

impl fmt::Debug for Nerdctl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.transport {
            NerdctlTransport::Direct {
                program,
                namespace,
                address,
                ..
            } => f
                .debug_struct("Nerdctl")
                .field("mode", &"direct")
                .field("program", program)
                .field("namespace", namespace)
                .field("address", address)
                .finish_non_exhaustive(),
            NerdctlTransport::Colima { colima, profile } => f
                .debug_struct("Nerdctl")
                .field("mode", &"colima")
                .field("program", &colima.program())
                .field("profile", profile)
                .finish_non_exhaustive(),
        }
    }
}

impl Default for Nerdctl {
    fn default() -> Self {
        Self::direct()
    }
}

impl Nerdctl {
    /// Create a direct `nerdctl` adapter invoking `"nerdctl"` on `PATH`.
    #[must_use]
    pub fn direct() -> Self {
        Self {
            transport: NerdctlTransport::Direct {
                program: PathBuf::from("nerdctl"),
                namespace: None,
                address: None,
                host_env: None,
            },
        }
    }

    /// Create a Colima-backed `nerdctl` adapter that invokes
    /// `<colima> nerdctl --profile <profile> -- ...` with `COLIMA_HOME` (and
    /// optional `LIMA_HOME`) propagated from `colima`.
    ///
    /// # Errors
    /// Returns [`Error::InvalidSpec`] if `profile` is not a valid profile name.
    pub fn colima(colima: Colima, profile: impl Into<String>) -> Result<Self, Error> {
        let profile = profile.into();
        validate_profile_name(&profile)?;
        Ok(Self {
            transport: NerdctlTransport::Colima {
                colima: Box::new(colima),
                profile,
            },
        })
    }

    /// Override the `nerdctl` executable path when in direct mode.
    /// Has no effect on Colima-backed adapters (configure `Colima::with_program` instead).
    #[must_use]
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Self {
        if let NerdctlTransport::Direct {
            program: ref mut current,
            ..
        } = self.transport
        {
            *current = program.into();
        }
        self
    }

    /// Set the containerd namespace (`--namespace <ns>`) for direct `nerdctl`.
    #[must_use]
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        if let NerdctlTransport::Direct {
            namespace: ref mut current,
            ..
        } = self.transport
        {
            *current = Some(namespace.into());
        }
        self
    }

    /// Set the containerd socket address (`--address <addr>`) for direct `nerdctl`.
    #[must_use]
    pub fn with_address(mut self, address: impl Into<String>) -> Self {
        if let NerdctlTransport::Direct {
            address: ref mut current,
            ..
        } = self.transport
        {
            *current = Some(address.into());
        }
        self
    }

    /// Replace the inherited subprocess environment for direct `nerdctl`.
    /// `SSH_ASKPASS_REQUIRE=never` is still enforced.
    #[must_use]
    pub fn with_env(mut self, env: BTreeMap<OsString, OsString>) -> Self {
        if let NerdctlTransport::Direct {
            host_env: ref mut current,
            ..
        } = self.transport
        {
            *current = Some(env);
        }
        self
    }

    /// The executable path (`nerdctl` in direct mode, or `colima`'s program in Colima mode).
    #[must_use]
    pub fn program(&self) -> &OsStr {
        match &self.transport {
            NerdctlTransport::Direct { program, .. } => program.as_os_str(),
            NerdctlTransport::Colima { colima, .. } => colima.program(),
        }
    }

    /// The Colima profile name when running in Colima-backed mode.
    #[must_use]
    pub fn colima_profile(&self) -> Option<&str> {
        match &self.transport {
            NerdctlTransport::Direct { .. } => None,
            NerdctlTransport::Colima { profile, .. } => Some(profile.as_str()),
        }
    }

    /// Capability descriptor for this adapter's mode.
    #[must_use]
    pub const fn capabilities(&self) -> EngineCapabilities {
        match &self.transport {
            NerdctlTransport::Direct { .. } => EngineKind::Nerdctl.capabilities(),
            NerdctlTransport::Colima { .. } => EngineKind::ColimaNerdctl.capabilities(),
        }
    }

    /// Whether one environment entry can round-trip through nerdctl's
    /// line-oriented `--env-file`.
    #[must_use]
    pub fn env_file_supports(key: &str, value: &str) -> bool {
        env_file_supports(key, value)
    }

    /// Check CLI availability without starting a container.
    ///
    /// # Errors
    /// Returns [`Error`] if `nerdctl --version` cannot run or exits non-zero.
    pub fn version(&self) -> Result<(), Error> {
        self.control_status("nerdctl version", ["--version"])
    }

    /// Inspect one container and parse its canonical identity and labels.
    ///
    /// Pass [`InspectMode::AllowNerdctlNeverStarted`] when inspecting a
    /// container whose `ps` listing reported `Created` on nerdctl 2.3.1.
    ///
    /// # Errors
    /// Returns [`Error`] if the container name is invalid, `nerdctl inspect`
    /// fails, or the JSON cannot be parsed.
    pub fn inspect(&self, name: &str, mode: InspectMode) -> Result<InspectedContainer, Error> {
        validate_name(name)?;
        let stdout = self.control_stdout(
            "nerdctl inspect",
            ["inspect", "--type", "container", name],
            CONTROL_TIMEOUT,
        )?;
        parse_inspected_container(&stdout, mode).map_err(|_| {
            Error::InvalidOutput("nerdctl returned an invalid container inspect payload")
        })
    }

    /// Inspect multiple containers in a single `nerdctl inspect` call.
    ///
    /// # Errors
    /// Returns [`Error`] if any name is invalid, `nerdctl inspect` fails, or
    /// the JSON cannot be parsed.
    pub fn inspect_many(
        &self,
        names: &[&str],
        mode: InspectMode,
    ) -> Result<Vec<InspectedContainer>, Error> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        for name in names {
            validate_name(name)?;
        }
        let mut command = self.base_command()?;
        command.args(["inspect", "--type", "container"]).args(names);
        let output = Invocation::new(command, "nerdctl inspect", CONTROL_TIMEOUT).capture(false)?;
        require_success("nerdctl inspect", output.status)?;
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid engine output"))?;
        parse_inspected_containers(&stdout, mode).map_err(|_| {
            Error::InvalidOutput("nerdctl returned an invalid container inspect payload")
        })
    }

    /// List containers matching `filter` with structured status, ports, and
    /// Compose metadata rows.
    ///
    /// # Errors
    /// Returns [`Error`] if the filter is invalid, `nerdctl ps` fails, or a row
    /// cannot be parsed.
    pub fn list_rows(&self, filter: ContainerFilter<'_>) -> Result<Vec<ContainerRow>, Error> {
        let expression = filter_expression(filter)?;
        let stdout = self.control_stdout(
            "nerdctl ps",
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
            .map_err(|_| Error::InvalidOutput("nerdctl returned an invalid container listing row"))
    }

    fn base_command(&self) -> Result<Command, Error> {
        match &self.transport {
            NerdctlTransport::Direct {
                program,
                namespace,
                address,
                host_env,
            } => {
                if program.as_os_str().is_empty() || has_nul(program.as_os_str()) {
                    return Err(Error::InvalidSpec("invalid nerdctl executable path"));
                }
                let mut command = Command::new(program);
                if let Some(ns) = namespace {
                    if ns.is_empty() || ns.contains('\0') {
                        return Err(Error::InvalidSpec("invalid nerdctl namespace"));
                    }
                    command.args(["--namespace", ns]);
                }
                if let Some(addr) = address {
                    if addr.is_empty() || addr.contains('\0') {
                        return Err(Error::InvalidSpec("invalid containerd address"));
                    }
                    command.args(["--address", addr]);
                }
                if let Some(env) = host_env {
                    command.env_clear().envs(env);
                }
                command.env("SSH_ASKPASS_REQUIRE", "never");
                Ok(command)
            }
            NerdctlTransport::Colima { colima, profile } => {
                // Colima falls back to the user's default home when COLIMA_HOME
                // is not an existing directory. Refuse before reaching another
                // profile.
                if !colima.home().is_dir() {
                    return Err(Error::InvalidSpec(
                        "Colima home is not an existing directory",
                    ));
                }
                let mut command = colima.colima_command();
                command
                    .args(["nerdctl", "--profile", profile, "--"])
                    .env("SSH_ASKPASS_REQUIRE", "never");
                Ok(command)
            }
        }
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

impl Engine for Nerdctl {
    fn run(&self, spec: &ContainerSpec, timeout: Duration) -> Result<Invocation, Error> {
        if spec.keep_host_ids {
            return Err(Error::InvalidSpec("nerdctl does not support keep_host_ids"));
        }
        let mut command = self.base_command()?;
        let input = append_oci_run_flags(&mut command, spec)?;
        Ok(Invocation::new(command, "nerdctl run", timeout).with_input(input))
    }

    fn exec(&self, name: &str, argv: &[OsString], timeout: Duration) -> Result<Invocation, Error> {
        validate_name(name)?;
        if argv.is_empty() {
            return Err(Error::InvalidSpec("exec needs a command"));
        }
        validate_argv(argv)?;
        let mut command = self.base_command()?;
        command.args(["exec", name]).args(argv);
        Ok(Invocation::new(command, "nerdctl exec", timeout))
    }

    fn wait(&self, name: &str, timeout: Duration) -> Result<i32, Error> {
        validate_name(name)?;
        self.control_stdout("nerdctl wait", ["wait", name], timeout)?
            .trim()
            .parse()
            .map_err(|_| Error::InvalidOutput("nerdctl did not report a container exit code"))
    }

    fn stop(&self, name: &str, grace_secs: u32) -> Result<(), Error> {
        validate_name(name)?;
        let operation = "nerdctl stop";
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
        self.control_status("nerdctl kill", ["kill", name])
    }

    fn remove(&self, name: &str) -> Result<(), Error> {
        validate_name(name)?;
        self.control_status("nerdctl rm", ["rm", "--force", name])
    }

    fn list(&self, filter: ContainerFilter<'_>) -> Result<Vec<String>, Error> {
        let expression = filter_expression(filter)?;
        let stdout = self.control_stdout(
            "nerdctl ps",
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
        let operation = "nerdctl image inspect";
        // nerdctl has no `image exists` subcommand; `image inspect` exits 0 when
        // present and 1 when absent. Still fail when Colima itself is stopped.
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
            "nerdctl image inspect",
            ["image", "inspect", "--format", "{{.Id}}", image],
            CONTROL_TIMEOUT,
        )?;
        parse_first_non_empty_line(&stdout, "nerdctl did not report an image ID")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nerdctl_2_3_1_mounts_label_budget_counts_binds_and_volumes() {
        assert_eq!(estimate_mount_specs_label_bytes(&[]), 0);
        let mounts = vec![
            MountSpec::parse("/Users/dev/project:/workspace:ro").unwrap(),
            MountSpec::parse("cargo_cache:/usr/local/cargo").unwrap(),
        ];
        let bytes = estimate_mount_specs_label_bytes(&mounts);
        assert!(bytes > NERDCTL_MOUNTS_LABEL_KEY.len());
        assert!(nerdctl_mounts_label_fits(bytes));

        let many: Vec<MountSpec> = (0..40)
            .map(|i| {
                MountSpec::parse(&format!(
                    "long_project_volume_name_{i:02}:/workspace/very/deep/nested/mount/target_{i:02}"
                ))
                .unwrap()
            })
            .collect();
        let big = estimate_mount_specs_label_bytes(&many);
        assert!(big > NERDCTL_MOUNTS_LABEL_BUDGET_BYTES);
        assert!(!nerdctl_mounts_label_fits(big));
    }
}
