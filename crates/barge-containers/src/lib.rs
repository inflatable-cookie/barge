//! Container engines, Colima lifecycle, process transport, mount specs, environment lifecycle, lease coordination, and health probes.

pub mod backend;
mod cli_support;
pub mod colima;
pub mod compose;
pub mod docker;
pub mod environment;
pub mod health;
pub mod leases;
pub mod mount_spec;
pub mod nerdctl;
pub mod parse;
mod podman;
mod process;
pub mod transport;

// Fixtures publish fake programs through one helper. Cargo compiles it for the
// unit tests here, and the integration tests include the same file by path, so
// it uses `std` alone and no crate state.
#[cfg(test)]
mod testing;
#[cfg(test)]
mod testing_tests;

pub use backend::{BackendId, DockerTarget, EngineAbsence, EngineCapabilities, EngineKind};
pub use docker::Docker;
pub use mount_spec::{BindScope, MountOption, MountSource, MountSpec, MountSpecError};
pub use nerdctl::Nerdctl;
pub use podman::{Podman, Systemd};
pub use process::{Invocation, Running};

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

/// An engine operation failed. Diagnostics identify the operation without
/// printing its arguments, environment, or engine output.
#[derive(Debug)]
pub enum Error {
    /// The engine cannot represent the supplied settings.
    InvalidSpec(&'static str),
    /// The engine returned output that could not be interpreted.
    InvalidOutput(&'static str),
    /// Preparing, starting, or waiting for a subprocess failed.
    Io {
        /// Operation that failed.
        operation: &'static str,
        /// Underlying I/O error.
        source: io::Error,
    },
    /// The subprocess missed its deadline.
    Deadline(&'static str),
    /// The caller requested cancellation.
    Cancelled(&'static str),
    /// The engine did not complete a control operation successfully.
    Failed {
        /// Operation that failed.
        operation: &'static str,
        /// Engine or launcher exit status.
        status: ExitStatus,
        /// Bounded raw output, when captured by the operation.
        output: Option<FailureOutput>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpec(reason) | Self::InvalidOutput(reason) => f.write_str(reason),
            Self::Io { operation, source } => write!(f, "cannot run {operation}: {source}"),
            Self::Deadline(operation) => write!(f, "{operation} exceeded its deadline"),
            Self::Cancelled(operation) => write!(f, "{operation} was cancelled"),
            Self::Failed {
                operation, status, ..
            } => format_failure(f, operation, *status),
        }
    }
}

pub(crate) fn format_failure(
    f: &mut fmt::Formatter<'_>,
    operation: &str,
    status: ExitStatus,
) -> fmt::Result {
    if let Some(signal) = status.signal() {
        let name = match signal {
            libc::SIGKILL => "SIGKILL",
            libc::SIGTERM => "SIGTERM",
            libc::SIGINT => "SIGINT",
            libc::SIGQUIT => "SIGQUIT",
            libc::SIGABRT => "SIGABRT",
            libc::SIGSEGV => "SIGSEGV",
            libc::SIGPIPE => "SIGPIPE",
            libc::SIGHUP => "SIGHUP",
            libc::SIGALRM => "SIGALRM",
            libc::SIGILL => "SIGILL",
            libc::SIGBUS => "SIGBUS",
            libc::SIGFPE => "SIGFPE",
            libc::SIGUSR1 => "SIGUSR1",
            libc::SIGUSR2 => "SIGUSR2",
            libc::SIGCHLD => "SIGCHLD",
            libc::SIGCONT => "SIGCONT",
            libc::SIGSTOP => "SIGSTOP",
            libc::SIGTSTP => "SIGTSTP",
            libc::SIGTTIN => "SIGTTIN",
            libc::SIGTTOU => "SIGTTOU",
            libc::SIGTRAP => "SIGTRAP",
            libc::SIGURG => "SIGURG",
            libc::SIGXCPU => "SIGXCPU",
            libc::SIGXFSZ => "SIGXFSZ",
            libc::SIGVTALRM => "SIGVTALRM",
            libc::SIGPROF => "SIGPROF",
            libc::SIGWINCH => "SIGWINCH",
            libc::SIGSYS => "SIGSYS",
            _ => "signal",
        };
        write!(f, "{operation} was killed by {name} ({signal})")
    } else if let Some(code) = status.code() {
        write!(f, "{operation} failed (exit code {code})")
    } else {
        write!(f, "{operation} failed ({status})")
    }
}

impl Error {
    pub(crate) fn failed(operation: &'static str, status: ExitStatus) -> Self {
        Self::Failed {
            operation,
            status,
            output: None,
        }
    }
}

/// Raw output retained from a failed command. It may contain workload data
/// and is omitted from diagnostics. Treat the bytes like successful output.
pub struct FailureOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl FailureOutput {
    /// Tail of standard output, up to 16 KiB.
    pub fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    /// Tail of standard error, up to 16 KiB.
    pub fn stderr(&self) -> &[u8] {
        &self.stderr
    }
}

impl fmt::Debug for FailureOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FailureOutput").finish_non_exhaustive()
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A host path mounted at an absolute path inside a container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindMount {
    /// Host file, directory or socket.
    pub source: PathBuf,
    /// Destination in the container.
    pub target: PathBuf,
    /// Whether the container can only read this mount.
    pub read_only: bool,
}

/// Network access for a container.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Network {
    /// Use the engine's normal isolated network.
    #[default]
    Default,
    /// Use the engine host's network namespace.
    Host,
    /// Disable container networking.
    None,
}

/// Optional ceilings on a container's resources.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceLimits {
    /// Maximum resident memory budget, in bytes.
    pub memory_bytes: Option<u64>,
    /// CPU quota as a percentage of one core. Values above 100 allow more cores.
    pub cpu_percent: Option<u32>,
    /// Maximum number of processes in the container.
    pub processes: Option<u32>,
}

/// Environment overrides for the workload. The values are omitted from Debug.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Environment(BTreeMap<String, String>);

impl From<BTreeMap<String, String>> for Environment {
    fn from(values: BTreeMap<String, String>) -> Self {
        Self(values)
    }
}

impl fmt::Debug for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment").finish_non_exhaustive()
    }
}

/// Settings for an attached run of a locally available image.
#[derive(Clone, Debug, Default)]
pub struct ContainerSpec {
    /// Local image reference or ID.
    pub image: String,
    /// Optional container name.
    pub name: Option<String>,
    /// Command and arguments to run in the image.
    pub argv: Vec<OsString>,
    /// Host paths to bind into the container.
    pub mounts: Vec<BindMount>,
    /// Workload environment overrides.
    pub env: Environment,
    /// User or numeric UID, optionally followed by a group or GID.
    pub user: Option<String>,
    /// Working directory inside the container.
    pub workdir: Option<PathBuf>,
    /// Network access.
    pub network: Network,
    /// Labels for ownership and discovery.
    pub labels: BTreeMap<String, String>,
    /// Resource ceilings.
    pub limits: ResourceLimits,
    /// Use a small init process to reap children.
    pub init: bool,
    /// Remove the container after it exits.
    pub remove_on_exit: bool,
    /// Map the engine caller's user and group IDs to the same IDs inside.
    pub keep_host_ids: bool,
    /// Clear the image's entrypoint and use the supplied command directly.
    pub clear_entrypoint: bool,
    /// Disable SELinux separation for workloads binding host-owned paths.
    pub disable_selinux_labels: bool,
}

/// Filter for listing containers, including stopped containers.
#[derive(Clone, Copy, Debug)]
pub enum ContainerFilter<'a> {
    /// Match the exact container name.
    Name(&'a str),
    /// Match a label and its value.
    Label {
        /// Label key.
        key: &'a str,
        /// Label value.
        value: &'a str,
    },
}

/// Operations shared by container engines.
pub trait Engine {
    /// Prepare an attached, non-interactive run.
    fn run(&self, spec: &ContainerSpec, timeout: Duration) -> Result<Invocation, Error>;

    /// Prepare an attached command in a running container.
    fn exec(&self, name: &str, argv: &[OsString], timeout: Duration) -> Result<Invocation, Error>;

    /// Wait for a container to stop and return its exit code.
    fn wait(&self, name: &str, timeout: Duration) -> Result<i32, Error>;

    /// Request a graceful stop and allow this many seconds before killing.
    fn stop(&self, name: &str, grace_secs: u32) -> Result<(), Error>;

    /// Kill the container.
    fn kill(&self, name: &str) -> Result<(), Error>;

    /// Force-remove the container.
    fn remove(&self, name: &str) -> Result<(), Error>;

    /// List container names matching the filter.
    fn list(&self, filter: ContainerFilter<'_>) -> Result<Vec<String>, Error>;

    /// Check whether the image is present locally.
    fn image_exists(&self, image: &str) -> Result<bool, Error>;

    /// Read the ID of a local image.
    fn image_id(&self, image: &str) -> Result<String, Error>;
}
