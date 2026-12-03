//! Exact PID-file authority for explicit recovery of a managed profile.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{colima_profile_force_stop_advice_for, ColimaAdviceMode};

#[cfg(target_os = "macos")]
pub(super) use macos::{process_executable, Host};

// Test-only fake hosts cannot inspect macOS processes. Refuse any pidfile
// rather than claiming a real process is absent or signalling it.
#[cfg(all(not(target_os = "macos"), any(test, feature = "testing")))]
pub(super) struct Host;
#[cfg(all(not(target_os = "macos"), any(test, feature = "testing")))]
impl Processes for Host {
    fn start_time(&mut self, _pid: libc::pid_t) -> io::Result<Option<ProcessStart>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "host process inspection unavailable",
        ))
    }
    fn command(&mut self, _pid: libc::pid_t) -> io::Result<ProcessCommand> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "host process inspection unavailable",
        ))
    }
    fn kill(&mut self, _pid: libc::pid_t) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "host process signalling unavailable",
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PidFile {
    pid: libc::pid_t,
    modified: SystemTime,
    device: u64,
    inode: u64,
}

fn read_pidfile(path: &Path) -> Result<Option<PidFile>, String> {
    let mut file = match OpenOptions::new()
        .read(true)
        // O_NONBLOCK keeps even a FIFO at this path from blocking the open.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot open pidfile: {error}")),
    };
    let before = file.metadata().map_err(|error| error.to_string())?;
    if !before.is_file() {
        return Err("expected a regular pidfile".to_owned());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(65)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let after = file.metadata().map_err(|error| error.to_string())?;
    let named = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !named.is_file() || !same_file(&before, &after) || !same_file(&after, &named) {
        return Err("pidfile changed while reading".to_owned());
    }
    if bytes.len() > 64 {
        return Err("pidfile exceeds 64 bytes".to_owned());
    }
    let pid = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .filter(|&pid| pid > 1)
        .ok_or("invalid PID")?;
    Ok(Some(PidFile {
        pid,
        modified: after.modified().map_err(|error| error.to_string())?,
        device: after.dev(),
        inode: after.ino(),
    }))
}

fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
}

// Identity is compared only within one invocation on one boot. The PID is
// carried separately and the kernel's start timestamp identifies its generation.
type ProcessStart = Duration;

pub(super) struct ProcessCommand {
    executable: PathBuf,
    args: Vec<OsString>,
}

pub(super) trait Processes {
    fn start_time(&mut self, pid: libc::pid_t) -> io::Result<Option<ProcessStart>>;
    fn command(&mut self, pid: libc::pid_t) -> io::Result<ProcessCommand>;
    /// Signal one PID immediately after the caller rechecks its generation.
    fn kill(&mut self, pid: libc::pid_t) -> io::Result<bool>;
}

fn owns_hostagent(command: &ProcessCommand, instance: &Path) -> bool {
    let Some((argv0, args)) = command.args.split_first() else {
        return false;
    };
    let limactl = Some(std::ffi::OsStr::new("limactl"));
    if command.executable.file_name() != limactl || Path::new(argv0).file_name() != limactl {
        return false;
    }
    let args = match args {
        [subcommand, args @ ..] if subcommand == "hostagent" => args,
        [debug, subcommand, args @ ..] if debug == "--debug" && subcommand == "hostagent" => args,
        _ => return false,
    };
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    has_path_option(options, "--pidfile", &instance.join("ha.pid"))
        && has_path_option(options, "--socket", &instance.join("ha.sock"))
}

fn has_path_option(args: &[OsString], flag: &str, expected: &Path) -> bool {
    let mut values = args.iter().enumerate().filter_map(|(i, arg)| {
        if arg == flag {
            Some(args.get(i + 1).map(Path::new))
        } else {
            // An alternate or repeated spelling leaves the effective value
            // ambiguous. Lima launches the hostagent with separate arguments.
            let arg = arg.as_encoded_bytes();
            arg.strip_prefix(flag.as_bytes())
                .is_some_and(|rest| rest.starts_with(b"="))
                .then_some(None)
        }
    });
    values.next() == Some(Some(expected)) && values.next().is_none()
}

fn cleanup(
    processes: &mut impl Processes,
    instance: &Path,
    graceful_ok: bool,
) -> Result<Vec<String>, String> {
    let mut steps = Vec::new();
    let mut errors = Vec::new();
    let mut missing = Vec::new();
    let mut present = false;
    for name in ["ha.pid", "vz.pid"] {
        let path = instance.join(name);
        match read_pidfile(&path) {
            Ok(Some(file)) => {
                present = true;
                match terminate_pidfile(processes, &path, &file, instance) {
                    Ok(step) => steps.push(format!("{name}: PID {} {step}", file.pid)),
                    Err(error) => errors.push(format!("{name}: PID {} {error}", file.pid)),
                }
            }
            Ok(None) => missing.push(name),
            Err(error) => errors.push(format!("{name}: {error}")),
        }
    }
    if (!graceful_ok || present) && !missing.is_empty() {
        errors.push(format!(
            "missing profile pidfile(s): {}",
            missing.join(", ")
        ));
    }
    if errors.is_empty() {
        Ok(steps)
    } else {
        steps.extend(errors);
        Err(steps.join("\n"))
    }
}

fn terminate_pidfile(
    processes: &mut impl Processes,
    path: &Path,
    file: &PidFile,
    instance: &Path,
) -> Result<&'static str, String> {
    let pid = file.pid;
    let Some(start) = processes
        .start_time(pid)
        .map_err(|error| format!("identity unavailable: {error}"))?
    else {
        return Ok("already exited");
    };
    if !file
        .modified
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|mtime| start <= mtime)
    {
        return Err("started after the pidfile write or its start time is unprovable".to_owned());
    }
    if !check_hostagent(processes, pid, instance)? {
        return Ok("exited while reading arguments");
    }

    // Re-read the command and named file after obtaining the original proof.
    // Check the generation last, immediately before the numeric signal.
    match check_hostagent(processes, pid, instance) {
        Ok(false) => return Ok("exited before signalling"),
        Ok(true) => {}
        Err(error) => return Err(format!("refused: {error}")),
    }
    if read_pidfile(path)?.as_ref() != Some(file) {
        return Err("refused because the pidfile changed".to_owned());
    }
    match processes
        .start_time(pid)
        .map_err(|error| format!("identity recheck failed: {error}"))?
    {
        None => return Ok("exited before signalling"),
        Some(current) if current != start => {
            return Err("refused because its identity changed".to_owned())
        }
        Some(_) => {}
    }
    if !processes
        .kill(pid)
        .map_err(|error| format!("refused: {error}"))?
    {
        return Ok("exited before signalling");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match processes.start_time(pid) {
            Ok(None) => return Ok("stopped"),
            Ok(Some(current)) if current != start => return Ok("stopped (PID reused)"),
            Ok(Some(_)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("survived SIGKILL".to_owned());
                }
                std::thread::sleep(Duration::from_millis(100).min(remaining));
            }
            Err(error) => return Err(format!("exit unverified: {error}")),
        }
    }
}

/// `false` means the process disappeared while reading its argv.
fn check_hostagent(
    processes: &mut impl Processes,
    pid: libc::pid_t,
    instance: &Path,
) -> Result<bool, String> {
    match processes.command(pid) {
        Ok(command) if owns_hostagent(&command, instance) => Ok(true),
        Ok(_) => Err("does not belong to the selected profile's hostagent".to_owned()),
        Err(_) if matches!(processes.start_time(pid), Ok(None)) => Ok(false),
        Err(error) => Err(format!("arguments unavailable: {error}")),
    }
}

pub(super) fn terminate(
    processes: &mut impl Processes,
    instance: &Path,
    profile: &str,
    graceful_ok: bool,
    advice_mode: ColimaAdviceMode,
    caller: &str,
) -> Result<Vec<String>, String> {
    cleanup(processes, instance, graceful_ok).map_err(|error| {
        format!(
            "{error}\n{} External limactl shell and SSH processes are not signalled.",
            colima_profile_force_stop_advice_for(caller, profile, advice_mode)
        )
    })
}
