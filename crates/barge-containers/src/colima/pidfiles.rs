//! Stale nerdctl health-check pid files in a managed profile's guest.
//!
//! nerdctl 2.3.1 starts every health check as a containerd exec process named
//! `health-check-<id>` and never deletes it, so containerd's runtime-v2 task
//! directory keeps one `health-check-<id>.pid` file per check, indefinitely.
//! Across a profile's stack that is tens of thousands of files per container
//! per day, and `/run` is a tmpfs with a finite inode count. Once it fills,
//! every `exec` and `create` in the profile fails with `no space left on
//! device`. nerdctl 2.4.1 deletes the exec process in a `defer`, which removes
//! the leak at its source.
//!
//! A host cannot upgrade the runtime inside a running profile, so this prunes
//! exactly the leaked files: those matching the exact `health-check-*.pid`
//! name, directly inside a containerd runtime-v2 task directory, and older than
//! [`HEALTHCHECK_PIDFILE_STALE_MINUTES`].

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::runtime::{require_macos_host, ColimaError};
use super::Colima;
use crate::Invocation;

/// The containerd runtime-v2 task root inside the Colima VM. Each container's
/// exec pid files sit directly below `<root>/<namespace>/<container>/`.
pub const HEALTHCHECK_TASK_ROOT: &str = "/run/containerd/io.containerd.runtime.v2.task";

/// The only file name pattern the prune may ever match.
pub const HEALTHCHECK_PIDFILE_PATTERN: &str = "health-check-*.pid";

/// A pid file younger than this may belong to a health check still in flight,
/// so the prune never touches it.
pub const HEALTHCHECK_PIDFILE_STALE_MINUTES: u64 = 10;

const PRUNE_OPERATION: &str = "prune stale nerdctl health-check pid files";

/// The result of one bounded prune.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HealthCheckPidFilePrune {
    /// Matching files before the prune.
    pub before: u64,
    /// Matching files after the prune.
    pub after: u64,
}

impl HealthCheckPidFilePrune {
    /// Files the prune removed. `before - after` is the durable truth: a
    /// concurrent health check may add a fresh file, which the prune correctly
    /// leaves alone.
    pub fn deleted(&self) -> u64 {
        self.before.saturating_sub(self.after)
    }

    /// `removed 268184 stale nerdctl health-check pid file(s); 907 remain`
    pub fn summary(&self) -> String {
        format!(
            "removed {} stale nerdctl health-check pid file(s); {} remain",
            self.deleted(),
            self.after
        )
    }
}

impl Colima {
    /// Delete the leaked pid files older than
    /// [`HEALTHCHECK_PIDFILE_STALE_MINUTES`] under the exact containerd task
    /// root, and report the counts around the deletion. `timeout` bounds the one
    /// `colima ssh` call, which runs from `workdir`. A profile the caller did not
    /// declare as managed is refused. macOS only.
    pub fn prune_health_check_pidfiles(
        &self,
        profile: &str,
        workdir: &Path,
        timeout: Duration,
    ) -> Result<HealthCheckPidFilePrune, ColimaError> {
        self.prune_health_check_pidfiles_for_os(self.host_os(), profile, workdir, timeout)
    }

    pub(super) fn prune_health_check_pidfiles_for_os(
        &self,
        host_os: &str,
        profile: &str,
        workdir: &Path,
        timeout: Duration,
    ) -> Result<HealthCheckPidFilePrune, ColimaError> {
        require_macos_host(host_os, PRUNE_OPERATION)?;
        self.require_managed(profile, PRUNE_OPERATION)?;
        let script = prune_script_for(HEALTHCHECK_TASK_ROOT);
        let mut command: Command = self.colima_command();
        command.current_dir(workdir).args([
            "ssh",
            "--profile",
            profile,
            "--",
            "sudo",
            "-n",
            "sh",
            "-c",
            script.as_str(),
        ]);
        let output = Invocation::new(command, PRUNE_OPERATION, timeout)
            .output()
            .map_err(|error| super::invocation_error(error, PRUNE_OPERATION, timeout))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_prune(&stdout).ok_or_else(|| {
            if output.status.success() {
                ColimaError::Parse {
                    operation: PRUNE_OPERATION,
                    detail: "the VM prune did not report before and after counts",
                }
            } else {
                ColimaError::CommandFailed {
                    operation: PRUNE_OPERATION,
                    code: output.status.code(),
                    stdout: super::runtime::sanitize_output(&stdout),
                    stderr: super::runtime::sanitize_output(&String::from_utf8_lossy(
                        &output.stderr,
                    )),
                }
            }
        })
    }
}

/// The prune for one task root. It prints the matching-file count before and
/// after, so the caller reports real counts rather than trusting `find`'s exit
/// status. Production passes only [`HEALTHCHECK_TASK_ROOT`]; tests pass a
/// private tree.
fn prune_script_for(root: &str) -> String {
    format!(
        "root={root}; pattern='{HEALTHCHECK_PIDFILE_PATTERN}'; \
         printf 'before '; \
         find \"$root\" -mindepth 3 -maxdepth 3 -type f -name \"$pattern\" 2>/dev/null | wc -l; \
         find \"$root\" -mindepth 3 -maxdepth 3 -type f -name \"$pattern\" -mmin +{HEALTHCHECK_PIDFILE_STALE_MINUTES} -delete 2>/dev/null; \
         printf 'after '; \
         find \"$root\" -mindepth 3 -maxdepth 3 -type f -name \"$pattern\" 2>/dev/null | wc -l"
    )
}

/// Parse the prune's `before <n>` and `after <n>` lines. A report missing
/// either count is not evidence of anything.
fn parse_prune(stdout: &str) -> Option<HealthCheckPidFilePrune> {
    let mut before = None;
    let mut after = None;
    for line in stdout.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("before") => before = fields.next().and_then(|value| value.parse().ok()),
            Some("after") => after = fields.next().and_then(|value| value.parse().ok()),
            _ => {}
        }
    }
    Some(HealthCheckPidFilePrune {
        before: before?,
        after: after?,
    })
}

#[cfg(test)]
mod tests;
