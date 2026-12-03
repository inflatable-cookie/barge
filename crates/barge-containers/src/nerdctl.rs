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
use crate::transport::{ColimaTransport, TransportSpec};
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

/// Width of nerdctl's per-socket data-store directory hash
/// (`pkg/clientutil.getAddrHash`).
const NERDCTL_VOLUME_STORE_ADDR_HASH_BYTES: usize = 8;

/// Estimated `nerdctl/mounts` label size with nerdctl <= 2.3.1's 2% safety
/// reserve applied before checking [`NERDCTL_MOUNTS_LABEL_BUDGET_BYTES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MountsLabelEstimate {
    /// Raw byte length of `nerdctl/mounts` key plus compact JSON array value.
    pub total_bytes: usize,
    /// Conservative 2% safety reserve (`total_bytes.div_ceil(50)`).
    pub safety_margin_bytes: usize,
    /// `total_bytes + safety_margin_bytes`, compared against
    /// [`NERDCTL_MOUNTS_LABEL_BUDGET_BYTES`].
    pub guarded_bytes: usize,
}

impl MountsLabelEstimate {
    /// Whether `guarded_bytes` fits within the conservative nerdctl <= 2.3.1
    /// preflight budget.
    #[must_use]
    pub const fn fits(&self) -> bool {
        nerdctl_mounts_label_fits(self.guarded_bytes)
    }
}

/// Return `true` when a guarded `nerdctl/mounts` label size (key + value +
/// reserve) stays strictly below the conservative nerdctl <= 2.3.1 preflight
/// budget ([`NERDCTL_MOUNTS_LABEL_BUDGET_BYTES`]).
#[must_use]
pub const fn nerdctl_mounts_label_fits(guarded_bytes: usize) -> bool {
    guarded_bytes < NERDCTL_MOUNTS_LABEL_BUDGET_BYTES
}

/// Conservative 2% safety reserve added to a raw `nerdctl/mounts` label byte
/// estimate before checking [`nerdctl_mounts_label_fits`].
#[must_use]
pub const fn nerdctl_mounts_safety_margin(total_bytes: usize) -> usize {
    total_bytes.div_ceil(50)
}

/// Render the exact `dockercompat.MountPoint` JSON row nerdctl 2.3.1 records
/// inside `nerdctl/mounts` for one [`MountSpec`].
///
/// nerdctl builds it from `dockercompat.MountPoint`, whose field order is
/// `Type`, `Name`, `Source`, `Destination`, `Driver`, `Mode`, `RW`,
/// `Propagation`. `Name` and `Driver` carry `omitempty` (present for volumes,
/// omitted for binds). Named volumes resolve to
/// `/var/lib/nerdctl/<8-hex-addr-hash>/volumes/default/<name>/_data`; an
/// 8-zero placeholder keeps the byte length exact when the socket hash is
/// unknown before runtime. Strings use Go's HTML-sensitive JSON escaping.
#[must_use]
pub fn nerdctl_mount_row_json(mount: &MountSpec) -> String {
    let target = mount.target().to_string_lossy();
    let mode = if mount.is_read_only() { "ro" } else { "" };
    let rw = !mount.is_read_only();
    match mount.source() {
        MountSource::Bind(path) => {
            let source = path.to_string_lossy();
            format!(
                "{{\"Type\":\"bind\",\"Source\":{},\"Destination\":{},\"Mode\":{},\"RW\":{rw},\"Propagation\":\"\"}}",
                go_json_string(&source),
                go_json_string(&target),
                go_json_string(mode),
            )
        }
        MountSource::Volume(name) => {
            let source = format!(
                "/var/lib/nerdctl/{}/volumes/default/{name}/_data",
                "0".repeat(NERDCTL_VOLUME_STORE_ADDR_HASH_BYTES)
            );
            format!(
                "{{\"Type\":\"volume\",\"Name\":{},\"Source\":{},\"Destination\":{},\"Driver\":\"local\",\"Mode\":{},\"RW\":{rw},\"Propagation\":\"\"}}",
                go_json_string(name),
                go_json_string(&source),
                go_json_string(&target),
                go_json_string(mode),
            )
        }
    }
}

/// Render the exact `dockercompat.MountPoint` JSON row nerdctl 2.3.1 records
/// for an option-less `--tmpfs=<target>` mount (`pkg/mountutil.ProcessFlagTmpfs`).
#[must_use]
pub fn nerdctl_tmpfs_row_json(target: &str) -> String {
    format!(
        "{{\"Type\":\"tmpfs\",\"Source\":\"tmpfs\",\"Destination\":{},\"Mode\":\"noexec,nosuid,nodev\",\"RW\":true,\"Propagation\":\"\"}}",
        go_json_string(target),
    )
}

/// Estimate the raw `nerdctl/mounts` label byte length (key plus compact JSON
/// array value) for a slice of [`MountSpec`] entries on nerdctl <= 2.3.1.
#[must_use]
pub fn estimate_mount_specs_label_bytes(mounts: &[MountSpec]) -> usize {
    let rows_len: usize = mounts
        .iter()
        .map(|mount| nerdctl_mount_row_json(mount).len())
        .sum();
    NERDCTL_MOUNTS_LABEL_KEY.len() + 2 + rows_len + mounts.len().saturating_sub(1)
}

/// Estimate the `nerdctl/mounts` label size and 2% safety reserve for a slice
/// of [`MountSpec`] entries on nerdctl <= 2.3.1.
#[must_use]
pub fn estimate_mount_specs_label(mounts: &[MountSpec]) -> MountsLabelEstimate {
    let total_bytes = estimate_mount_specs_label_bytes(mounts);
    let safety_margin_bytes = nerdctl_mounts_safety_margin(total_bytes);
    MountsLabelEstimate {
        total_bytes,
        safety_margin_bytes,
        guarded_bytes: total_bytes.saturating_add(safety_margin_bytes),
    }
}

fn go_json_string(value: &str) -> String {
    let json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    json.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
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

    pub(crate) fn prepare_compose_command(
        &self,
        mut request: TransportSpec,
    ) -> Result<Invocation, Error> {
        if let NerdctlTransport::Colima { colima, profile } = &self.transport {
            if !request.env.0.is_empty() || request.workdir.is_some() {
                // The wrapper drops ordinary overrides and puts prefixed ones
                // into sudo argv. Use the VM transport for private environment
                // input or a guest cwd requested by a native engine operation.
                request.argv.insert(0, OsString::from("nerdctl"));
                request.user = Some("root".to_owned());
                return ColimaTransport::new(colima, profile, None)?.prepare_deferred(&request);
            }
            let mut command = colima_nerdctl_command(colima, profile);
            command.args(request.argv);
            // The wrapper copies these inherited entries into guest argv.
            for (key, _) in std::env::vars_os() {
                let bytes = key.as_encoded_bytes();
                if bytes.starts_with(b"CONTAINERD_") || bytes.starts_with(b"NERDCTL_") {
                    command.env_remove(key);
                }
            }
            return Ok(Invocation::new(command, request.operation, request.timeout)
                .require_colima_home(colima.home().to_path_buf()));
        }
        let mut command = self.base_command()?;
        command
            .args(&request.argv)
            .envs(&request.env.0)
            .env("SSH_ASKPASS_REQUIRE", "never");
        if let Some(dir) = request.workdir {
            command.current_dir(dir);
        }
        Ok(Invocation::new(command, request.operation, request.timeout))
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
                Ok(colima_nerdctl_command(colima, profile))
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

fn colima_nerdctl_command(colima: &Colima, profile: &str) -> Command {
    let mut command = colima.colima_command();
    command
        .args(["nerdctl", "--profile", profile, "--"])
        .env("SSH_ASKPASS_REQUIRE", "never");
    command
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
            return Err(Error::failed(operation, output.status));
        }
        match output.status.code() {
            Some(1) => Ok(false),
            _ => Err(Error::failed(operation, output.status)),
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
    fn nerdctl_2_3_1_two_row_label_matches_observed_570_byte_vector() {
        // Observed nerdctl 2.3.1 `nerdctl/mounts` two-row shape (one named
        // volume + one read-only config bind): 556-byte JSON array + 14-byte
        // key = 570 bytes.
        let volume = MountSpec::volume(
            "shared-mariadb-0721de3e-000000-mysql-data",
            "/var/lib/mysql",
        )
        .unwrap();
        let config_bind = MountSpec::bind(
            "/Users/dev/.barge0/shared-services/barge0-shared-mariadb-0721de3e/4356adb260ed9652c1b4c547fe8d8e0148cdd0fbfcf1293a0c586c9c50f98e67/.barge0/runtime/compose/mysql.conf",
            "/docker-entrypoint-initdb.d/10-extra-databases.sql",
        )
        .unwrap()
        .with_option(crate::MountOption::ReadOnly)
        .unwrap();

        let vol_row = nerdctl_mount_row_json(&volume);
        let bind_row = nerdctl_mount_row_json(&config_bind);
        assert_eq!(
            vol_row,
            "{\"Type\":\"volume\",\"Name\":\"shared-mariadb-0721de3e-000000-mysql-data\",\"Source\":\"/var/lib/nerdctl/00000000/volumes/default/shared-mariadb-0721de3e-000000-mysql-data/_data\",\"Destination\":\"/var/lib/mysql\",\"Driver\":\"local\",\"Mode\":\"\",\"RW\":true,\"Propagation\":\"\"}"
        );
        assert_eq!(
            bind_row,
            "{\"Type\":\"bind\",\"Source\":\"/Users/dev/.barge0/shared-services/barge0-shared-mariadb-0721de3e/4356adb260ed9652c1b4c547fe8d8e0148cdd0fbfcf1293a0c586c9c50f98e67/.barge0/runtime/compose/mysql.conf\",\"Destination\":\"/docker-entrypoint-initdb.d/10-extra-databases.sql\",\"Mode\":\"ro\",\"RW\":false,\"Propagation\":\"\"}"
        );
        let value = format!("[{vol_row},{bind_row}]");
        assert_eq!(value.len(), 556);
        let total = estimate_mount_specs_label_bytes(&[volume, config_bind]);
        assert_eq!(total, 570);
        assert_eq!(total, value.len() + NERDCTL_MOUNTS_LABEL_KEY.len());
    }

    #[test]
    fn nerdctl_2_3_1_tmpfs_row_and_go_json_escaping_match_engine_format() {
        assert_eq!(
            nerdctl_tmpfs_row_json("/run/app/secrets"),
            "{\"Type\":\"tmpfs\",\"Source\":\"tmpfs\",\"Destination\":\"/run/app/secrets\",\"Mode\":\"noexec,nosuid,nodev\",\"RW\":true,\"Propagation\":\"\"}"
        );
        let escaped = MountSpec::bind("/workspace/a<&>\u{2028}\u{2029}", "/workspace")
            .unwrap()
            .with_option(crate::MountOption::ReadOnly)
            .unwrap();
        let row = nerdctl_mount_row_json(&escaped);
        assert!(row.contains("\\u003c\\u0026\\u003e\\u2028\\u2029"), "{row}");
        assert_eq!(
            estimate_mount_specs_label_bytes(&[]),
            NERDCTL_MOUNTS_LABEL_KEY.len() + 2
        );
    }

    #[test]
    fn nerdctl_2_3_1_twenty_one_row_shape_and_two_percent_reserve() {
        let source = format!("/{}", "s".repeat(61));
        let target = format!("/{}", "d".repeat(27));
        let writable = MountSpec::bind(&source, &target).unwrap();
        let read_only = MountSpec::bind(&source, &target)
            .unwrap()
            .with_option(crate::MountOption::ReadOnly)
            .unwrap();
        assert_eq!(nerdctl_mount_row_json(&writable).len(), 171);
        assert_eq!(nerdctl_mount_row_json(&read_only).len(), 174);

        let mut mounts = vec![writable; 20];
        mounts.push(read_only);
        let estimate = estimate_mount_specs_label(&mounts);
        assert_eq!(estimate.total_bytes, 3630);
        assert_eq!(estimate.safety_margin_bytes, 73);
        assert_eq!(estimate.guarded_bytes, 3703);
        assert!(estimate.fits());

        assert!(nerdctl_mounts_label_fits(
            NERDCTL_MOUNTS_LABEL_BUDGET_BYTES - 1
        ));
        assert!(!nerdctl_mounts_label_fits(
            NERDCTL_MOUNTS_LABEL_BUDGET_BYTES
        ));

        let many: Vec<MountSpec> = (0..25)
            .map(|i| {
                MountSpec::volume(
                    format!("long_project_volume_name_{i:02}"),
                    format!("/workspace/very/deep/nested/mount/target_{i:02}"),
                )
                .unwrap()
            })
            .collect();
        let over = estimate_mount_specs_label(&many);
        assert!(!over.fits());
        assert!(over.guarded_bytes >= NERDCTL_MOUNTS_LABEL_BUDGET_BYTES);
    }
}
