//! Wake-on-LAN packet generation and sending.
use crate::{Error, ErrorKind, Machine, Result};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Parse colon, hyphen or compact 12-digit MAC addresses.
pub fn parse_mac(value: &str) -> Result<[u8; 6]> {
    let bytes = value.as_bytes();
    let compact = match bytes.len() {
        12 if bytes.iter().all(u8::is_ascii_hexdigit) => value.to_string(),
        17 if matches!(bytes[2], b':' | b'-')
            && [2, 5, 8, 11, 14]
                .iter()
                .all(|index| bytes[*index] == bytes[2])
            && bytes.iter().enumerate().all(|(index, byte)| {
                [2, 5, 8, 11, 14].contains(&index) || byte.is_ascii_hexdigit()
            }) =>
        {
            value
                .chars()
                .filter(|character| *character != ':' && *character != '-')
                .collect()
        }
        14 if bytes[4] == b'.'
            && bytes[9] == b'.'
            && bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| [4, 9].contains(&index) || byte.is_ascii_hexdigit()) =>
        {
            value
                .chars()
                .filter(|character| *character != '.')
                .collect()
        }
        _ => return Err(Error::usage(format!("invalid MAC address {value:?}"))),
    };
    let mut mac = [0; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&compact[i * 2..i * 2 + 2], 16)
            .map_err(|_| Error::usage(format!("invalid MAC address {value:?}")))?;
    }
    Ok(mac)
}

pub(crate) fn format_mac(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Build the 102-byte Wake-on-LAN magic packet.
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        chunk.copy_from_slice(&mac);
    }
    packet
}

/// Minimal injectable UDP sender; tests can inspect traffic without a network
/// send.
pub trait DatagramSender {
    /// Send one datagram to `destination`, reporting how many bytes went out.
    fn send_to(&self, bytes: &[u8], destination: SocketAddr) -> io::Result<usize>;
}

/// How a machine wake request was delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeResult {
    /// A Wake-on-LAN magic packet was sent.
    MagicPacket {
        /// UDP destination of the packet.
        destination: SocketAddr,
        /// Number of packet bytes sent.
        bytes_sent: usize,
    },
    /// The configured command remained running for the startup window, or
    /// exited successfully within it.
    Command,
}

/// The real sender: one UDP socket with broadcast enabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct UdpSender;

impl DatagramSender for UdpSender {
    fn send_to(&self, bytes: &[u8], destination: SocketAddr) -> io::Result<usize> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        socket.send_to(bytes, destination)
    }
}

/// Send the magic packet for `machine` and report the address it went to.
pub fn wake(machine: &Machine, sender: &impl DatagramSender) -> Result<(SocketAddr, usize)> {
    let mac = machine.mac().ok_or_else(|| {
        Error::refused(format!(
            "machine {:?} has no MAC address recorded yet; pair it first",
            machine.name()
        ))
    })?;
    let destination = SocketAddr::from((machine.broadcast(), machine.port()));
    let sent = sender
        .send_to(&magic_packet(parse_mac(mac)?), destination)
        .map_err(|e| {
            Error::new(
                ErrorKind::Io,
                format!("cannot send Wake-on-LAN packet to {destination}: {e}"),
            )
        })?;
    if sent != 102 {
        return Err(Error::new(
            ErrorKind::Io,
            format!("sent {sent} of 102 Wake-on-LAN bytes to {destination}"),
        ));
    }
    Ok((destination, sent))
}

/// Wake using the configured argv when present, otherwise send Wake-on-LAN.
///
/// A configured command is run without a shell and with only the caller's
/// `PATH` and `HOME` variables. If it exits during its first second, its status
/// is logged and a non-zero exit is returned as an error. A still-running
/// command is left detached from this caller.
pub fn wake_configured(machine: &Machine, sender: &impl DatagramSender) -> Result<WakeResult> {
    let Some(argv) = machine.wake_command() else {
        let (destination, bytes_sent) = wake(machine, sender)?;
        return Ok(WakeResult::MagicPacket {
            destination,
            bytes_sent,
        });
    };

    let program = argv
        .first()
        .filter(|program| !program.is_empty())
        .ok_or_else(|| {
            Error::usage("wake command must contain a non-empty program as its first argument")
        })?;
    let mut command = Command::new(program);
    command
        .args(&argv[1..])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        // SAFETY: setsid(2) is async-signal-safe and gives the child its own
        // session, process group, and no controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    for name in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command.spawn().map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!(
                "cannot start wake command for {:?}: {error}",
                machine.name()
            ),
        )
    })?;

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait().map_err(|error| {
            Error::new(
                ErrorKind::Io,
                format!(
                    "cannot read wake command status for {:?}: {error}",
                    machine.name()
                ),
            )
        })? {
            Some(status) => {
                if !status.success() {
                    return Err(Error::new(
                        ErrorKind::Io,
                        format!("wake command for {:?} exited with {status}", machine.name()),
                    )
                    .wake_command_exit());
                }
                return Ok(WakeResult::Command);
            }
            None if Instant::now() >= deadline => {
                let _ = std::thread::Builder::new()
                    .name("barge-wake-reap".into())
                    .spawn(move || {
                        let _ = child.wait();
                    });
                return Ok(WakeResult::Command);
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Run the configured host-side stop command with a bounded wait.
pub fn stop_configured(machine: &Machine) -> Result<()> {
    let argv = machine
        .stop_command()
        .ok_or_else(|| Error::usage("stop command is not configured"))?;
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in ["PATH", "HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe in the child.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    let mut child = command.spawn().map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!(
                "cannot start stop command for {:?}: {error}",
                machine.name()
            ),
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!("stop command for {:?} exited with {status}", machine.name()),
                ))
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::new(ErrorKind::Io, "stop command timed out"));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::new(
                    ErrorKind::Io,
                    format!("cannot read stop command status: {error}"),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct UnexpectedSender;

    impl DatagramSender for UnexpectedSender {
        fn send_to(&self, _bytes: &[u8], _destination: SocketAddr) -> io::Result<usize> {
            panic!("configured wake command sent Wake-on-LAN")
        }
    }

    fn script(path: &std::path::Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn configured_machine(argv: Vec<String>) -> Machine {
        Machine::new_without_mac("vm", "localhost")
            .unwrap()
            .with_wake_command(Some(argv))
            .unwrap()
    }

    fn process_group(output: &str) -> i32 {
        output
            .split_whitespace()
            .next()
            .expect("ps prints a process group")
            .parse::<i32>()
            .unwrap()
    }

    fn wait_for_file(path: &std::path::Path, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        while !path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn wake_command_starts_in_its_own_session() {
        let temp = tempfile::tempdir().unwrap();
        let script_path = temp.path().join("session");
        let output_path = temp.path().join("session.txt");
        // macOS calls the session-ID field `sess`; procps accepts it on Linux too.
        script(
            &script_path,
            "/bin/ps -o pgid=,sess= -p \"$$\" > \"$1.tmp\" && /bin/mv \"$1.tmp\" \"$1\"",
        );
        let machine = configured_machine(vec![
            script_path.to_string_lossy().into_owned(),
            output_path.to_string_lossy().into_owned(),
        ]);

        assert_eq!(
            wake_configured(&machine, &UnexpectedSender).unwrap(),
            WakeResult::Command
        );

        let child_output = wait_for_file(&output_path, Duration::from_secs(5));
        let child_pgid = process_group(&child_output);
        let current_pid = std::process::id().to_string();
        let current_output = std::process::Command::new("/bin/ps")
            .args(["-o", "pgid=", "-p", current_pid.as_str()])
            .output()
            .unwrap();
        assert!(current_output.status.success());
        let current_output = String::from_utf8(current_output.stdout).unwrap();
        let current_pgid = process_group(&current_output);

        assert_ne!(
            child_pgid, current_pgid,
            "wake command has its own process group"
        );
    }

    #[test]
    fn wake_command_inherits_only_path_and_home() {
        const CHILD: &str = "BARGE_WAKE_ENV_PROBE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let script = std::env::var("BARGE_WAKE_ENV_PROBE_SCRIPT").unwrap();
            let output = std::env::var("BARGE_WAKE_ENV_PROBE_OUTPUT").unwrap();
            let machine = configured_machine(vec![script, output]);
            assert_eq!(
                wake_configured(&machine, &UnexpectedSender).unwrap(),
                WakeResult::Command
            );
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let script_path = temp.path().join("environment");
        let output_path = temp.path().join("environment.txt");
        script(
            &script_path,
            "/usr/bin/env > \"$1.tmp\" && /bin/mv \"$1.tmp\" \"$1\"",
        );
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wol::tests::wake_command_inherits_only_path_and_home",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("BARGE_WAKE_ENV_PROBE_SCRIPT", &script_path)
            .env("BARGE_WAKE_ENV_PROBE_OUTPUT", &output_path)
            .env("BARGE_WAKE_ENV_SENTINEL", "must-not-be-inherited")
            .status()
            .unwrap();
        assert!(status.success());

        let environment = wait_for_file(&output_path, Duration::from_secs(5));
        assert!(environment.lines().any(|line| line.starts_with("PATH=")));
        assert!(environment.lines().any(|line| line.starts_with("HOME=")));
        for variable in [
            CHILD,
            "BARGE_WAKE_ENV_PROBE_SCRIPT",
            "BARGE_WAKE_ENV_PROBE_OUTPUT",
            "BARGE_WAKE_ENV_SENTINEL",
        ] {
            assert!(
                !environment
                    .lines()
                    .any(|line| line.starts_with(&format!("{variable}="))),
                "unexpected inherited variable {variable}"
            );
        }
    }

    #[test]
    fn wake_command_keeps_running_after_the_startup_window() {
        let temp = tempfile::tempdir().unwrap();
        let messages = temp.path().join("messages");
        assert!(Command::new("mkfifo")
            .arg(&messages)
            .status()
            .unwrap()
            .success());
        let machine = configured_machine(vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "printf 'started\ncompleted\n' > \"$1\"".to_owned(),
            "_".to_owned(),
            messages.display().to_string(),
        ]);

        // The command waits for a FIFO reader, which opens only after wake
        // returns. Its completion proves wake left the running child alive.
        assert_eq!(
            wake_configured(&machine, &UnexpectedSender).unwrap(),
            WakeResult::Command
        );
        let received = std::fs::read_to_string(&messages).unwrap();
        assert_eq!(
            received.lines().collect::<Vec<_>>(),
            ["started", "completed"]
        );
    }

    #[test]
    fn a_missing_wake_program_is_an_io_error() {
        let machine = configured_machine(vec!["/path/that/does/not/exist/barge-wake".to_owned()]);
        let error = wake_configured(&machine, &UnexpectedSender).unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Io);
        assert!(error.message().contains("cannot start wake command"));
    }
}
