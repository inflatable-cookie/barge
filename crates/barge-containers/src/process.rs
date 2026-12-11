//! Non-interactive subprocesses with an execution budget and group teardown.

use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};

use crate::Error;

const POLL: Duration = Duration::from_millis(10);
pub(crate) const FAILURE_OUTPUT_LIMIT: usize = 16 * 1024;

/// A prepared command with private input and an execution budget.
#[must_use = "a prepared invocation must be started"]
pub struct Invocation {
    command: Command,
    operation: &'static str,
    timeout: Duration,
    stdin: Input,
    stdin_prefix: Option<File>,
    required_directory: Option<PathBuf>,
}

impl fmt::Debug for Invocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invocation")
            .field("operation", &self.operation)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

enum Input {
    Closed,
    File(File),
    Pipe,
}

struct PrefixedInput {
    prefix: File,
    source: Option<File>,
}

impl Invocation {
    /// Wrap a local command, such as a service-manager control call. The
    /// supplied operation is a static label safe to include in diagnostics.
    /// Commands without an explicit working directory run from `/`.
    pub fn new(mut command: Command, operation: &'static str, timeout: Duration) -> Self {
        if command.get_current_dir().is_none() {
            command.current_dir("/");
        }
        Self {
            command,
            operation,
            timeout,
            stdin: Input::Closed,
            stdin_prefix: None,
            required_directory: None,
        }
    }

    pub(crate) fn require_colima_home(mut self, home: PathBuf) -> Self {
        self.required_directory = Some(home);
        self
    }

    /// Use a private file as stdin, starting from its current offset. When a
    /// transport supplies a prefix, the file streams after it under the
    /// invocation deadline.
    pub fn with_input(mut self, input: Option<File>) -> Self {
        self.stdin = input.map_or(Input::Closed, Input::File);
        self
    }

    /// Give a spawned process a writable stdin pipe, after any private
    /// transport input has been sent.
    pub fn with_piped_stdin(mut self) -> Self {
        self.stdin = Input::Pipe;
        self
    }

    pub(crate) fn with_stdin_prefix(mut self, prefix: File) -> Self {
        self.stdin_prefix = Some(prefix);
        self
    }

    /// The executable path.
    pub fn program(&self) -> &OsStr {
        self.command.get_program()
    }

    /// Rendered arguments. Workload environment values are held separately.
    pub fn arguments(&self) -> impl Iterator<Item = &OsStr> {
        self.command.get_args()
    }

    /// Start a process with piped stdout and stderr and no terminal. Stdin is
    /// null by default. Its group is killed at the deadline.
    pub fn spawn(self) -> Result<Running, Error> {
        let mut running = self.start(Stdio::piped(), Stdio::piped())?;
        running.arm_deadline(None)?;
        Ok(running)
    }

    /// Run to completion or deadline and capture stdout and stderr.
    /// Output is the subprocess's data and may contain workload output.
    pub fn output(self) -> Result<Output, Error> {
        self.capture(true)
    }

    /// Run to completion or deadline, discarding output.
    pub fn status(self) -> Result<ExitStatus, Error> {
        self.status_until(None)
    }

    pub(crate) fn status_until(
        self,
        stop_requested: Option<&AtomicBool>,
    ) -> Result<ExitStatus, Error> {
        check_cancelled(stop_requested, self.operation)?;
        self.start(Stdio::null(), Stdio::null())?
            .wait_until(stop_requested)
    }

    pub(crate) fn status_with_stdout(self, stdout: File) -> Result<ExitStatus, Error> {
        self.start(Stdio::from(stdout), Stdio::null())?.wait()
    }

    pub(crate) fn observe_output(
        self,
        stop_requested: Option<&AtomicBool>,
        mut observe: impl FnMut(OutputStream, &[u8]),
    ) -> Result<ExitStatus, Error> {
        check_cancelled(stop_requested, self.operation)?;
        let pipe = || -> Result<_, Error> {
            let (reader, writer) = UnixStream::pair().map_err(|source| self.io(source))?;
            reader
                .set_nonblocking(true)
                .map_err(|source| self.io(source))?;
            Ok((reader, Stdio::from(OwnedFd::from(writer))))
        };
        let (stdout_reader, stdout) = pipe()?;
        let (stderr_reader, stderr) = pipe()?;
        let mut readers = [
            (OutputStream::Stdout, Some(stdout_reader)),
            (OutputStream::Stderr, Some(stderr_reader)),
        ];
        let mut running = self.start(stdout, stderr)?;
        running.arm_deadline(None)?;
        let operation = running.operation;
        let mut bytes = [0; 8192];
        let mut status = None;
        loop {
            check_cancelled(stop_requested, operation)?;
            let mut activity = false;
            for (stream, reader) in &mut readers {
                if let Some(socket) = reader {
                    match socket.read(&mut bytes) {
                        Ok(0) => *reader = None,
                        Ok(size) => {
                            activity = true;
                            observe(*stream, &bytes[..size]);
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => activity = true,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                        Err(source) => return Err(Error::Io { operation, source }),
                    }
                }
            }
            check_cancelled(stop_requested, operation)?;
            if let Some(exit) = status {
                if !activity || running.started.elapsed() >= running.timeout {
                    return Ok(exit);
                }
            } else {
                status = running.try_wait()?;
                if status.is_some() {
                    // Close writers left behind by the leader before draining
                    // the buffered output. Never wait for an inherited fd.
                    running.kill_group();
                } else if !activity {
                    thread::sleep(
                        POLL.min(running.timeout.saturating_sub(running.started.elapsed())),
                    );
                }
            }
        }
    }

    pub(crate) fn capture(self, stderr: bool) -> Result<Output, Error> {
        self.capture_inner(stderr, None, None)
    }

    pub(crate) fn capture_with_failure_tail(
        self,
        stop_requested: Option<&AtomicBool>,
    ) -> Result<Output, Error> {
        self.capture_inner(true, Some(FAILURE_OUTPUT_LIMIT), stop_requested)
    }

    fn capture_inner(
        self,
        stderr: bool,
        failure_limit: Option<usize>,
        stop_requested: Option<&AtomicBool>,
    ) -> Result<Output, Error> {
        check_cancelled(stop_requested, self.operation)?;
        // Regular files let the child write freely while we wait and let us
        // finish even if a descendant keeps an output descriptor open.
        let mut stdout_file = tempfile::tempfile().map_err(|source| self.io(source))?;
        let mut stderr_file = stderr
            .then(tempfile::tempfile)
            .transpose()
            .map_err(|source| self.io(source))?;
        let stdout = stdout_file.try_clone().map_err(|source| self.io(source))?;
        let stderr = stderr_file
            .as_ref()
            .map(std::fs::File::try_clone)
            .transpose()
            .map_err(|source| self.io(source))?;
        let operation = self.operation;
        let status = self
            .start(
                Stdio::from(stdout),
                stderr.map_or_else(Stdio::null, Stdio::from),
            )?
            .wait_until(stop_requested)?;
        let read = |file: &mut std::fs::File| -> io::Result<Vec<u8>> {
            if let Some(limit) = failure_limit.filter(|_| !status.success()) {
                file.seek(SeekFrom::Start(
                    file.metadata()?.len().saturating_sub(limit as u64),
                ))?;
                let mut bytes = Vec::new();
                file.take(limit as u64).read_to_end(&mut bytes)?;
                return Ok(bytes);
            }
            file.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        Ok(Output {
            status,
            stdout: read(&mut stdout_file).map_err(|source| Error::Io { operation, source })?,
            stderr: stderr_file
                .as_mut()
                .map(read)
                .transpose()
                .map_err(|source| Error::Io { operation, source })?
                .unwrap_or_default(),
        })
    }

    fn start(mut self, stdout: Stdio, stderr: Stdio) -> Result<Running, Error> {
        let started = Instant::now();
        // Colima falls back to its default home if the configured one is
        // missing. Check at launch so an invocation can be prepared earlier.
        if self
            .required_directory
            .as_ref()
            .is_some_and(|path| !path.is_dir())
        {
            return Err(Error::InvalidSpec(
                "Colima home is not an existing directory",
            ));
        }
        let (stdin, prefixed) = self.prepare_stdin();
        self.command.stdin(stdin).stdout(stdout).stderr(stderr);
        // SAFETY: setsid(2) is async-signal-safe. A new session also creates a
        // new process group and detaches the child from any controlling TTY.
        unsafe {
            self.command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = self.command.spawn().map_err(|source| {
            let source = if source.kind() == io::ErrorKind::NotFound {
                missing_spawn_reason(&self.command, source)
            } else {
                source
            };
            Error::Io {
                operation: self.operation,
                source,
            }
        })?;
        let mut running = Running {
            child,
            stdin_feeder: None,
            operation: self.operation,
            started,
            timeout: self.timeout,
            status: None,
            watchdog: None,
            group_closed: false,
        };
        if let Some(PrefixedInput { prefix, source }) = prefixed {
            running.send_stdin_prefix(prefix)?;
            if let Some(file) = source {
                let stdin_writer = running.stream_stdin_file(file)?;
                running.arm_deadline(Some(stdin_writer))?;
            }
        }
        Ok(running)
    }

    fn prepare_stdin(&mut self) -> (Stdio, Option<PrefixedInput>) {
        let input = std::mem::replace(&mut self.stdin, Input::Closed);
        match (input, self.stdin_prefix.take()) {
            (Input::Pipe, prefix) => (
                Stdio::piped(),
                prefix.map(|prefix| PrefixedInput {
                    prefix,
                    source: None,
                }),
            ),
            (Input::Closed, prefix) => (prefix.map_or_else(Stdio::null, Stdio::from), None),
            (Input::File(file), None) => (Stdio::from(file), None),
            (Input::File(file), Some(prefix)) => (
                Stdio::piped(),
                Some(PrefixedInput {
                    prefix,
                    source: Some(file),
                }),
            ),
        }
    }

    fn io(&self, source: io::Error) -> Error {
        Error::Io {
            operation: self.operation,
            source,
        }
    }
}

// ENOENT can also mean a missing script interpreter or dynamic loader. Only
// identify the executable or directory when the filesystem supports it.
fn missing_spawn_reason(command: &Command, source: io::Error) -> io::Error {
    let dir = command
        .get_current_dir()
        .unwrap_or_else(|| std::path::Path::new("/"));
    let program = std::path::Path::new(command.get_program());
    let path = command
        .get_envs()
        .find(|(key, _)| *key == "PATH")
        .map_or_else(
            || std::env::var_os("PATH"),
            |(_, value)| value.map(OsStr::to_os_string),
        );
    let exists = if program.components().count() > 1 || program.is_absolute() {
        dir.join(program).exists()
    } else {
        path.into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .any(|entry| dir.join(entry).join(program).exists())
    };
    let detail = if !dir.is_dir() {
        format!("working directory {} is missing", dir.display())
    } else if !exists {
        format!("program {} was not found", program.display())
    } else {
        format!("program or its interpreter could not be started: {source}")
    };
    io::Error::new(io::ErrorKind::NotFound, detail)
}

/// The subprocess stream that supplied an observed line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

pub(crate) fn check_cancelled(
    flag: Option<&AtomicBool>,
    operation: &'static str,
) -> Result<(), Error> {
    if flag.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(Error::Cancelled(operation));
    }
    Ok(())
}

/// A signal that can be sent to an owned subprocess group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Signal {
    /// SIGINT, an interrupt request.
    Interrupt,
    /// SIGTERM, a graceful termination request.
    Terminate,
    /// SIGKILL, immediate termination.
    Kill,
}

impl Signal {
    fn raw(self) -> libc::c_int {
        match self {
            Self::Interrupt => libc::SIGINT,
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
        }
    }
}

/// An owned subprocess group. The deadline kills the client group, and
/// dropping the handle closes and reaps it. Use the engine to stop or remove
/// an engine-managed container explicitly.
#[derive(Debug)]
pub struct Running {
    child: Child,
    stdin_feeder: Option<Child>,
    operation: &'static str,
    started: Instant,
    timeout: Duration,
    status: Option<ExitStatus>,
    watchdog: Option<DeadlineWatchdog>,
    group_closed: bool,
}

impl Running {
    /// Process group leader for this invocation.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    fn stream_stdin_file(&mut self, file: File) -> Result<OwnedFd, Error> {
        let pipe = self.child.stdin.take().ok_or(Error::InvalidSpec(
            "streaming transport input needs a stdin pipe",
        ))?;
        if self.started.elapsed() >= self.timeout {
            return Err(Error::Deadline(self.operation));
        }
        // Keep stdin open until the feeder's exit is observable. Otherwise a
        // client could accept EOF and exit before we can tell why it arrived.
        let stdin_writer = pipe
            .as_fd()
            .try_clone_to_owned()
            .map_err(|source| self.io(source))?;
        // File reads and pipe backpressure stay in a subprocess which the
        // invocation can stop and reap. Inherited stdin preserves the offset.
        let feeder = Command::new("/bin/cat")
            .current_dir("/")
            .stdin(file)
            .stdout(pipe)
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|source| self.io(source))?;
        self.stdin_feeder = Some(feeder);
        Ok(stdin_writer)
    }

    fn send_stdin_prefix(&mut self, mut prefix: File) -> Result<(), Error> {
        let operation = self.operation;
        let io_error = |source| Error::Io { operation, source };
        let stdin = self.child.stdin.as_mut().ok_or(Error::InvalidSpec(
            "transport input prefix needs a stdin pipe",
        ))?;
        let flags = fcntl_getfl(&*stdin).map_err(|error| io_error(error.into()))?;
        fcntl_setfl(&*stdin, flags | OFlags::NONBLOCK).map_err(|error| io_error(error.into()))?;
        let mut buffer = [0; 8192];
        loop {
            let size = prefix.read(&mut buffer).map_err(io_error)?;
            if size == 0 {
                break;
            }
            let mut remaining = &buffer[..size];
            while !remaining.is_empty() {
                let time_left = self.timeout.saturating_sub(self.started.elapsed());
                if time_left.is_zero() {
                    return Err(Error::Deadline(operation));
                }
                match stdin.write(remaining) {
                    Ok(0) => return Err(io_error(io::ErrorKind::WriteZero.into())),
                    Ok(size) => remaining = &remaining[size..],
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(POLL.min(time_left))
                    }
                    Err(source) => return Err(io_error(source)),
                }
            }
        }
        fcntl_setfl(&*stdin, flags).map_err(|error| io_error(error.into()))
    }

    /// Take the writable stdin pipe if the invocation requested one.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Take the pipe carrying subprocess stdout, if requested.
    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Take the pipe carrying subprocess stderr, if requested.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Signal the client process group. A group that has already gone away
    /// counts as success.
    pub fn signal(&self, signal: Signal) -> Result<(), Error> {
        if self.group_closed {
            return Ok(());
        }
        signal_group(self.child.id(), signal).map_err(|source| Error::Io {
            operation: self.operation,
            source,
        })
    }

    /// Poll client status while keeping its process group reserved for
    /// teardown. A missed deadline closes the group and returns an error.
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, Error> {
        if let Some(status) = self.status {
            return Ok(Some(status));
        }
        let status =
            ProcessStatus::observe(self.child.id(), self.stdin_feeder.as_ref().map(Child::id));
        let expired = self.started.elapsed() >= self.timeout;
        // The watchdog captures both statuses before signalling either group.
        let status = if expired {
            self.watchdog
                .take()
                .map_or_else(|| status, DeadlineWatchdog::finish)
        } else {
            status
        }
        .map_err(|source| self.io(source))?;
        // Commands can legitimately stop reading before EOF.
        if status
            .stdin_feeder
            .is_some_and(|status| !status.success() && status.signal() != Some(libc::SIGPIPE))
        {
            return Err(self.io(io::Error::other("could not stream transport input")));
        }
        if status.client.is_some() || !expired {
            self.status = status.client;
            return Ok(status.client);
        }
        self.kill_group();
        Err(Error::Deadline(self.operation))
    }

    /// Wait to completion or deadline. Pipes taken with `spawn` must be drained
    /// concurrently if the subprocess produces output.
    pub fn wait(self) -> Result<ExitStatus, Error> {
        self.wait_until(None)
    }

    fn wait_until(mut self, stop_requested: Option<&AtomicBool>) -> Result<ExitStatus, Error> {
        drop(self.child.stdin.take());
        loop {
            check_cancelled(stop_requested, self.operation)?;
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            thread::sleep(POLL.min(self.timeout.saturating_sub(self.started.elapsed())));
        }
    }

    /// Ask the client group to stop, then kill and reap any stragglers.
    pub fn terminate_group(&mut self, grace: Duration) {
        if self.group_closed {
            return;
        }
        let _ = self.signal(Signal::Terminate);
        let grace = grace.min(self.timeout.saturating_sub(self.started.elapsed()));
        let started = Instant::now();
        while let Some(remaining) = grace.checked_sub(started.elapsed()) {
            if !matches!(self.peek_status(), Ok(None)) {
                break;
            }
            thread::sleep(POLL.min(remaining));
        }
        self.kill_group();
    }

    /// Kill and reap the subprocess group, including descendants that
    /// outlived the immediate child.
    pub fn kill_group(&mut self) {
        if self.group_closed {
            return;
        }
        if let Some(watchdog) = self.watchdog.take() {
            watchdog.cancel();
        }
        kill_groups(self.child.id(), self.stdin_feeder.as_ref().map(Child::id));
        if let Some(mut feeder) = self.stdin_feeder.take() {
            let _ = feeder.wait();
        }
        let reaped = self.child.wait().ok();
        if self.status.is_none() {
            self.status = reaped;
        }
        self.group_closed = true;
    }

    fn arm_deadline(&mut self, mut stdin_writer: Option<OwnedFd>) -> Result<(), Error> {
        if self.watchdog.is_some() {
            return Ok(());
        }
        let pgid = self.child.id();
        let feeder_pgid = self.stdin_feeder.as_ref().map(Child::id);
        let started = self.started;
        let timeout = self.timeout;
        let (cancel, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .spawn(move || loop {
                let remaining = timeout.saturating_sub(started.elapsed());
                let interval = if stdin_writer.is_some() {
                    remaining.min(POLL)
                } else {
                    remaining
                };
                if receiver.recv_timeout(interval) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return Ok(ProcessStatus::default());
                }
                if started.elapsed() >= timeout {
                    let status = ProcessStatus::observe(pgid, feeder_pgid);
                    // Kill any stragglers even when the leader already exited.
                    kill_groups(pgid, feeder_pgid);
                    return status;
                }
                if let (Some(_), Some(feeder)) = (&stdin_writer, feeder_pgid) {
                    match peek_status(feeder) {
                        Ok(Some(_)) => stdin_writer = None,
                        Ok(None) => (),
                        Err(source) => {
                            kill_groups(pgid, feeder_pgid);
                            return Err(source);
                        }
                    }
                }
            })
            .map_err(|source| self.io(source))?;
        self.watchdog = Some(DeadlineWatchdog { cancel, thread });
        Ok(())
    }

    fn peek_status(&self) -> Result<Option<ExitStatus>, Error> {
        peek_status(self.child.id()).map_err(|source| self.io(source))
    }

    fn io(&self, source: io::Error) -> Error {
        Error::Io {
            operation: self.operation,
            source,
        }
    }
}

#[derive(Debug, Default)]
struct ProcessStatus {
    client: Option<ExitStatus>,
    stdin_feeder: Option<ExitStatus>,
}

impl ProcessStatus {
    fn observe(client: u32, stdin_feeder: Option<u32>) -> io::Result<Self> {
        Ok(Self {
            client: peek_status(client)?,
            stdin_feeder: stdin_feeder.map(peek_status).transpose()?.flatten(),
        })
    }
}

#[derive(Debug)]
struct DeadlineWatchdog {
    cancel: mpsc::Sender<()>,
    thread: JoinHandle<io::Result<ProcessStatus>>,
}

impl DeadlineWatchdog {
    fn finish(self) -> io::Result<ProcessStatus> {
        // Keep the cancellation channel open while the deadline is processed.
        let result = self.thread.join();
        drop(self.cancel);
        result.map_err(|_| io::Error::other("process deadline watchdog failed"))?
    }

    fn cancel(self) {
        let _ = self.cancel.send(());
        let _ = self.thread.join();
    }
}

fn peek_status(id: u32) -> io::Result<Option<ExitStatus>> {
    loop {
        // SAFETY: waitid only writes to the provided siginfo. WNOWAIT keeps
        // the child waitable so its PID cannot be reused before group teardown.
        let raw = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            if libc::waitid(
                libc::P_PID,
                id as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) != 0
            {
                let source = io::Error::last_os_error();
                if source.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(source);
            }
            if info.si_pid() == 0 {
                return Ok(None);
            }
            let status = info.si_status();
            match info.si_code {
                libc::CLD_EXITED => status << 8,
                libc::CLD_DUMPED => status | 0x80,
                _ => status,
            }
        };
        return Ok(Some(ExitStatus::from_raw(raw)));
    }
}

fn signal_group(id: u32, signal: Signal) -> io::Result<()> {
    let pgid = i32::try_from(id).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: Barge created this group and its leader remains waitable.
    if unsafe { libc::kill(-pgid, signal.raw()) } == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(())
}

fn kill_groups(client: u32, stdin_feeder: Option<u32>) {
    let _ = signal_group(client, Signal::Kill);
    if let Some(feeder) = stdin_feeder {
        let _ = signal_group(feeder, Signal::Kill);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill_group();
    }
}
