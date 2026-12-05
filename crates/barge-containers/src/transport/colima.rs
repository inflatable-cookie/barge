use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::colima::{validate_profile_name, Colima};
use crate::{Error, Invocation};

use super::{
    check_status, copy_output, has_nul, io_error, open_source, private_file, ProcessTransport,
    TransportProcess, TransportSpec,
};

/// Execute in a running Colima VM or one of its containerd containers.
/// The transport borrows Colima's executable and home configuration.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ColimaTransport<'colima> {
    colima: &'colima Colima,
    profile: String,
    container: Option<String>,
}

impl<'colima> ColimaTransport<'colima> {
    /// Target one running VM, or one container ID in its containerd runtime.
    pub fn new(
        colima: &'colima Colima,
        profile: &str,
        container: Option<&str>,
    ) -> Result<Self, Error> {
        validate_profile_name(profile)?;
        if container.is_some_and(|id| id.is_empty() || id.starts_with('-') || id.contains('\0')) {
            return Err(Error::InvalidSpec("invalid transport container ID"));
        }
        Ok(Self {
            colima,
            profile: profile.to_owned(),
            container: container.map(str::to_owned),
        })
    }

    /// Prepare the secret-free client argv and private input. Environment
    /// overrides bootstrap a bundled Linux executable with `/bin/sh`,
    /// basic file utilities and a writable, executable temporary directory.
    pub fn prepare(&self, request: &TransportSpec) -> Result<Invocation, Error> {
        self.require_home()?;
        self.prepare_deferred(request)
    }

    pub(crate) fn prepare_deferred(&self, request: &TransportSpec) -> Result<Invocation, Error> {
        request.validate()?;
        let stdin = request.stdin.is_some() || !request.env.0.is_empty();
        let workdir = request.workdir.as_deref();
        let mut command = self.exec_command(stdin, request.user.as_deref(), workdir);
        let vm_workdir = workdir.filter(|_| self.container.is_none());
        let prefix = if request.env.0.is_empty() {
            if let Some(dir) = vm_workdir {
                // Prevent `cd` from treating a directory named '-' as OLDPWD.
                let dir = if dir.is_relative() {
                    Path::new(".").join(dir)
                } else {
                    dir.to_path_buf()
                };
                command
                    .args(["/bin/sh", "-c", WORKDIR, "barge-transport"])
                    .arg(dir);
            }
            None
        } else {
            command
                .args(["/bin/sh", "-c", ENV_BOOTSTRAP, "barge-env-relay"])
                .arg(X86_RELAY.len().to_string())
                .arg(ARM_RELAY.len().to_string())
                .arg(vm_workdir.unwrap_or(Path::new("")));
            Some(env_input(request).map_err(|source| io_error(request.operation, source))?)
        };
        command.args(&request.argv);
        let invocation = request
            .invocation(command, request.stdin_file())?
            .require_colima_home(self.colima.home().to_path_buf());
        Ok(match prefix {
            Some(prefix) => invocation.with_stdin_prefix(prefix),
            None => invocation,
        })
    }

    fn require_home(&self) -> Result<(), Error> {
        // Colima can fall back to its default home when this directory is
        // absent. Refuse before a command can reach a different profile.
        if !self.colima.home().is_dir() {
            return Err(Error::InvalidSpec(
                "Colima home is not an existing directory",
            ));
        }
        Ok(())
    }

    fn exec_command(&self, stdin: bool, user: Option<&str>, workdir: Option<&Path>) -> Command {
        let mut command = self.colima.colima_command();
        let subcommand = if self.container.is_some() {
            "nerdctl"
        } else {
            "ssh"
        };
        command
            .args([subcommand, "--profile", &self.profile, "--"])
            .env("SSH_ASKPASS_REQUIRE", "never");
        if let Some(container) = &self.container {
            command.arg("exec");
            if stdin {
                command.arg("--interactive");
            }
            if let Some(user) = user {
                command.arg("--user").arg(user);
            }
            if let Some(workdir) = workdir {
                command.arg("--workdir").arg(workdir);
            }
            command.args(["--", container]);
        } else if let Some(user) = user {
            command.args(["sudo", "-n", "-u", user, "--"]);
        }
        command
    }

    fn file_command(
        &self,
        script: &str,
        remote: &Path,
        size: Option<u64>,
    ) -> Result<Command, Error> {
        if remote.file_name().is_none() || has_nul(remote.as_os_str()) {
            return Err(Error::InvalidSpec(
                "file transfer needs a destination or source filename",
            ));
        }
        self.require_home()?;
        let mut command = self.exec_command(size.is_some(), None, None);
        command.args(["/bin/sh", "-c", script, "barge-transfer"]);
        command.arg(remote);
        if let Some(size) = size {
            command.arg(size.to_string());
        }
        Ok(command)
    }
}

const X86_RELAY: &[u8] = include_bytes!("env_relay-x86_64.elf");
const ARM_RELAY: &[u8] = include_bytes!("env_relay-aarch64.elf");

const WORKDIR: &str = r#"CDPATH= cd -- "$1" >/dev/null || exit 125; shift; exec "$@""#;

// Both ELF images precede the private environment frame. Read precisely the
// two public chunks and leave the rest of the stream to the selected relay.
const ENV_BOOTSTRAP: &str = r#"
arch=$(uname -m) || exit 125
relay=$(mktemp -- "${TMPDIR:-/tmp}/.barge-env.XXXXXXXX") || exit 125
trap 'rm -f -- "$relay"' EXIT
trap 'exit 125' HUP INT TERM
x86=$1 arm=$2
shift 2
fullblock=0
if dd iflag=fullblock bs=1 count=0 </dev/null >/dev/null 2>&1; then
    fullblock=1
fi
copy_exact() {
    n=$1 out=$2
    if [ "$fullblock" = 1 ]; then
        blocks=$((n / 4096))
        rem=$((n % 4096))
        { [ "$blocks" -eq 0 ] || dd iflag=fullblock bs=4096 count="$blocks" 2>/dev/null; } >"$out" &&
        { [ "$rem" -eq 0 ] || dd bs=1 count="$rem" 2>/dev/null; } >>"$out"
    else
        dd bs=1 count="$n" of="$out" 2>/dev/null
    fi
}
case $arch in
    x86_64)
        copy_exact "$x86" "$relay" &&
        copy_exact "$arm" /dev/null || exit 125 ;;
    aarch64|arm64)
        copy_exact "$x86" /dev/null &&
        copy_exact "$arm" "$relay" || exit 125 ;;
    *) exit 125 ;;
esac
chmod 700 "$relay" || exit 125
exec "$relay" "$@"
"#;

fn env_input(request: &TransportSpec) -> io::Result<File> {
    private_file(|file| {
        let mut writer = BufWriter::new(file);
        writer.write_all(X86_RELAY)?;
        writer.write_all(ARM_RELAY)?;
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
        writer.flush()
    })
}

// Commit a complete upload with a same-directory rename. -T keeps a directory
// or a symlink to one from changing the destination of the rename.
const STAGE: &str = r#"
case $1 in */*) dir=${1%/*}/;; *) dir=./;; esac
tmp=$(mktemp -- "${dir}.barge-stage.XXXXXXXX") || exit 125
trap 'rm -f -- "$tmp"' EXIT
trap 'exit 125' HUP INT TERM
cat > "$tmp" && [ "$(wc -c < "$tmp")" -eq "$2" ] && mv -fT -- "$tmp" "$1"
"#;

const COLLECT: &str = r#"[ -f "$1" ] && exec cat -- "$1""#;

impl ProcessTransport for ColimaTransport<'_> {
    fn spawn(&self, request: &TransportSpec) -> Result<TransportProcess, Error> {
        self.prepare(request)?.spawn()
    }

    fn output(&self, request: &TransportSpec) -> Result<Output, Error> {
        self.prepare(request)?.output()
    }

    /// Publish a regular file using the guest's shell and Linux file utilities.
    /// The source should stay unchanged until the transfer completes.
    fn stage_file(&self, local: &Path, remote: &Path, timeout: Duration) -> Result<(), Error> {
        const OPERATION: &str = "stage Colima file";
        let input = open_source(local, OPERATION)?;
        let size = input
            .metadata()
            .map_err(|source| io_error(OPERATION, source))?
            .len();
        let command = self.file_command(STAGE, remote, Some(size))?;
        let status = Invocation::new(command, OPERATION, timeout)
            .with_input(Some(input))
            .status()?;
        check_status(status, OPERATION)
    }

    /// Retrieve file contents through stdout and publish after a successful exit.
    fn collect_file(&self, remote: &Path, local: &Path, timeout: Duration) -> Result<(), Error> {
        const OPERATION: &str = "collect Colima file";
        let command = self.file_command(COLLECT, remote, None)?;
        copy_output(
            Invocation::new(command, OPERATION, timeout),
            local,
            OPERATION,
        )
    }
}
