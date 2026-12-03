use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::colima::{validate_profile_name, Colima};
use crate::{Error, Invocation};

use super::{
    append_exec, check_status, copy_output, has_nul, invocation, io_error, open_source,
    ProcessTransport, TransportProcess, TransportSpec,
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

    /// Prepare the secret-free client argv and private input. A container
    /// with an environment override needs a POSIX shell at `/bin/sh`.
    pub fn prepare(&self, request: &TransportSpec) -> Result<Invocation, Error> {
        request.validate()?;
        let stdin = request.stdin.is_some() || !request.env.0.is_empty();
        let workdir = request.workdir.as_deref();
        let mut command = self.exec_command(stdin, request.user.as_deref(), workdir)?;
        let mut argv = Vec::new();
        append_exec(
            &mut argv,
            request,
            workdir.filter(|_| self.container.is_none()),
        );
        command.args(argv);
        invocation(command, request)
    }

    fn exec_command(
        &self,
        stdin: bool,
        user: Option<&str>,
        workdir: Option<&Path>,
    ) -> Result<Command, Error> {
        // Colima can fall back to its default home when this directory is
        // absent. Refuse before a command can reach a different profile.
        if !self.colima.home().is_dir() {
            return Err(Error::InvalidSpec(
                "Colima home is not an existing directory",
            ));
        }
        let mut command = self.colima.colima_command();
        let subcommand = if self.container.is_some() {
            "nerdctl"
        } else {
            "ssh"
        };
        command.args([subcommand, "--profile", &self.profile, "--"]);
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
        Ok(command)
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
        let mut command = self.exec_command(size.is_some(), None, None)?;
        command.args(["/bin/sh", "-c", script, "barge-transfer"]);
        command.arg(remote);
        if let Some(size) = size {
            command.arg(OsString::from(size.to_string()));
        }
        Ok(command)
    }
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
