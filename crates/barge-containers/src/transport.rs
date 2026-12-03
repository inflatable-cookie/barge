//! Execute argv and move files on a host, Colima VM or container.

mod colima;
mod lease;

pub use colima::ColimaTransport;
pub use lease::{LeaseState, LeasedResource};

pub use crate::process::Signal;
pub use crate::Running as TransportProcess;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

use crate::{Environment, Error, Invocation};

/// A non-interactive process request. Keep workload values in `env` or
/// `stdin` and use a static diagnostic label in `operation`.
#[non_exhaustive]
pub struct TransportSpec {
    /// Secret-free executable and arguments.
    pub argv: Vec<OsString>,
    /// Workload environment overrides.
    pub env: Environment,
    /// Working directory in the target.
    pub workdir: Option<PathBuf>,
    /// Account in the target. Colima containers also accept UID/GID syntax.
    pub user: Option<String>,
    /// Private input, delivered verbatim after the environment relay.
    pub stdin: Option<Vec<u8>>,
    /// Maximum time for the client subprocess.
    pub timeout: Duration,
    /// Static operation label safe to report in errors.
    pub operation: &'static str,
}

impl TransportSpec {
    /// Build a request with default target user and directory, an empty
    /// environment override, and closed stdin.
    pub fn new(argv: Vec<OsString>, timeout: Duration, operation: &'static str) -> Self {
        Self {
            argv,
            env: Environment::default(),
            workdir: None,
            user: None,
            stdin: None,
            timeout,
            operation,
        }
    }

    fn validate(&self) -> Result<(), Error> {
        if self
            .argv
            .first()
            .is_none_or(|arg| arg.is_empty() || arg.as_encoded_bytes().starts_with(b"-"))
        {
            return Err(Error::InvalidSpec("transport needs an executable"));
        }
        if self
            .argv
            .iter()
            .map(OsString::as_os_str)
            .chain(self.workdir.as_deref().map(Path::as_os_str))
            .chain(self.user.as_deref().map(OsStr::new))
            .any(has_nul)
        {
            return Err(Error::InvalidSpec("transport arguments cannot contain NUL"));
        }
        if self.env.0.iter().any(|(key, value)| {
            let mut name = key.bytes();
            !name
                .next()
                .is_some_and(|ch| ch == b'_' || ch.is_ascii_alphabetic())
                || !name.all(|ch| ch == b'_' || ch.is_ascii_alphanumeric())
                || value.contains('\0')
        }) {
            return Err(Error::InvalidSpec(
                "transport needs portable environment names and NUL-free values",
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for TransportSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportSpec")
            .field("operation", &self.operation)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Execute in a resource and transfer regular file contents. For remote
/// resources, the process handle controls the local client group. The caller
/// manages any separate guest process lifetime.
pub trait ProcessTransport {
    /// Start a deadline-bound client with stdout and stderr pipes.
    fn spawn(&self, request: &TransportSpec) -> Result<TransportProcess, Error>;

    /// Run within the deadline and capture the exit status and raw output.
    /// Workload output can contain sensitive data.
    fn output(&self, request: &TransportSpec) -> Result<Output, Error>;

    /// Publish the contents of a local regular file to the resource.
    fn stage_file(&self, local: &Path, remote: &Path, timeout: Duration) -> Result<(), Error>;

    /// Retrieve a regular file from the resource and publish it locally.
    fn collect_file(&self, remote: &Path, local: &Path, timeout: Duration) -> Result<(), Error>;
}

/// Run directly on the local host under the current account. Environment
/// overrides use `python3` on the host's PATH.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct LocalTransport;

impl LocalTransport {
    /// Use this host as the resource.
    pub fn new() -> Self {
        Self
    }

    /// Prepare the local invocation without starting it.
    pub fn prepare(&self, request: &TransportSpec) -> Result<Invocation, Error> {
        request.validate()?;
        if request.user.is_some() {
            return Err(Error::InvalidSpec("local transport uses the current user"));
        }
        let mut argv = Vec::new();
        append_exec(&mut argv, request, None);
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        if let Some(workdir) = &request.workdir {
            command.current_dir(workdir);
        }
        invocation(command, request)
    }
}

impl ProcessTransport for LocalTransport {
    fn spawn(&self, request: &TransportSpec) -> Result<TransportProcess, Error> {
        self.prepare(request)?.spawn()
    }

    fn output(&self, request: &TransportSpec) -> Result<Output, Error> {
        self.prepare(request)?.output()
    }

    fn stage_file(&self, local: &Path, remote: &Path, timeout: Duration) -> Result<(), Error> {
        copy_local(local, remote, timeout, "stage local file")
    }

    fn collect_file(&self, remote: &Path, local: &Path, timeout: Duration) -> Result<(), Error> {
        copy_local(remote, local, timeout, "collect local file")
    }
}

// Read exactly the environment frame with unbuffered reads, then pass the
// remaining stdin to exec. A shell would interpret names such as UID and PPID.
const ENV_RELAY: &str = r#"
import os
import signal
import sys

def read_exact(size):
    data = bytearray()
    while len(data) < size:
        chunk = os.read(0, min(size - len(data), 65536))
        if not chunk:
            raise EOFError
        data.extend(chunk)
    return bytes(data)

try:
    size = int.from_bytes(read_exact(8), "little")
    frame = read_exact(size)
    if not frame.endswith(b"\0"):
        raise ValueError
    env = os.environb.copy()
    env.update(entry.split(b"=", 1) for entry in frame[:-1].split(b"\0"))
    if sys.argv[1]:
        os.chdir(sys.argv[1])
    # Restore the defaults CPython changes at startup before replacing it.
    for name in ("SIGPIPE", "SIGXFZ", "SIGXFSZ"):
        sig = getattr(signal, name, None)
        if sig is not None:
            signal.signal(sig, signal.SIG_DFL)
    os.execvpe(sys.argv[2], sys.argv[2:], env)
except (EOFError, OSError, ValueError):
    sys.stderr.write("barge environment relay failed\n")
    sys.exit(125)
"#;

const WORKDIR_RELAY: &str = r#"CDPATH= cd -- "$1" >/dev/null || exit 125; shift; exec "$@""#;

fn append_exec(argv: &mut Vec<OsString>, request: &TransportSpec, workdir: Option<&Path>) {
    if !request.env.0.is_empty() {
        argv.extend(["python3", "-I", "-S", "-c", ENV_RELAY].map(OsString::from));
        argv.push(workdir.map_or_else(OsString::new, directory_arg));
    } else if let Some(workdir) = workdir {
        argv.extend(["/bin/sh", "-c", WORKDIR_RELAY, "barge-transport"].map(OsString::from));
        argv.push(directory_arg(workdir));
    }
    argv.extend(request.argv.iter().cloned());
}

fn directory_arg(path: &Path) -> OsString {
    // Keep `cd` from interpreting '-' as OLDPWD.
    if path.is_relative() {
        Path::new(".").join(path).into_os_string()
    } else {
        path.as_os_str().to_owned()
    }
}

fn invocation(command: Command, request: &TransportSpec) -> Result<Invocation, Error> {
    let input = private_input(request).map_err(|source| io_error(request.operation, source))?;
    Ok(Invocation::new(command, request.operation, request.timeout).with_input(input))
}

fn private_input(request: &TransportSpec) -> io::Result<Option<File>> {
    if request.env.0.is_empty() && request.stdin.is_none() {
        return Ok(None);
    }
    let mut file = tempfile::tempfile()?;
    let mut writer = BufWriter::new(&mut file);
    if !request.env.0.is_empty() {
        let size: u64 = request
            .env
            .0
            .iter()
            .map(|(key, value)| (key.len() + value.len() + 2) as u64)
            .sum();
        writer.write_all(&size.to_le_bytes())?;
        for (key, value) in &request.env.0 {
            write!(writer, "{key}={value}\0")?;
        }
    }
    if let Some(bytes) = &request.stdin {
        writer.write_all(bytes)?;
    }
    writer.flush()?;
    drop(writer);
    file.rewind()?;
    Ok(Some(file))
}

fn has_nul(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().contains(&0)
}

fn io_error(operation: &'static str, source: io::Error) -> Error {
    Error::Io { operation, source }
}

fn open_source(path: &Path, operation: &'static str) -> Result<File, Error> {
    // Refuse FIFOs without waiting for another process to open the other end.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|source| io_error(operation, source))?;
    if !file
        .metadata()
        .map_err(|source| io_error(operation, source))?
        .is_file()
    {
        return Err(Error::InvalidSpec(
            "file transfer needs a regular source file",
        ));
    }
    Ok(file)
}

fn copy_local(
    source: &Path,
    destination: &Path,
    timeout: Duration,
    operation: &'static str,
) -> Result<(), Error> {
    let input = open_source(source, operation)?;
    let invocation =
        Invocation::new(Command::new("/bin/cat"), operation, timeout).with_input(Some(input));
    copy_output(invocation, destination, operation)
}

fn copy_output(
    invocation: Invocation,
    destination: &Path,
    operation: &'static str,
) -> Result<(), Error> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let io = |source| io_error(operation, source);
    let file = tempfile::NamedTempFile::new_in(parent).map_err(io)?;
    let stdout = file.as_file().try_clone().map_err(io)?;
    check_status(invocation.status_with_stdout(stdout)?, operation)?;
    file.persist(destination).map_err(|error| io(error.error))?;
    Ok(())
}

fn check_status(status: ExitStatus, operation: &'static str) -> Result<(), Error> {
    if status.success() {
        Ok(())
    } else {
        Err(Error::Failed { operation, status })
    }
}
