//! Guest maintenance for a managed Colima profile after a teardown: dropping
//! the guest's page, dentry and inode caches so the VirtioFS references a
//! workspace left behind are released.
//!
//! Maintenance is best effort. A refused, failed or timed-out drop never
//! changes a teardown's outcome, and every helper here refuses a profile the
//! caller did not declare as managed.

use std::path::Path;
use std::process::Output;
use std::thread;
use std::time::{Duration, Instant};

use super::runtime::{require_macos_host, ColimaError};
use super::Colima;
use crate::Invocation;

/// Bounds the guest cache drop that follows a teardown.
pub const CACHE_DROP_TIMEOUT: Duration = Duration::from_secs(20);

const HANDLE_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);
const HANDLE_SETTLE_INTERVAL: Duration = Duration::from_millis(250);

/// Runs inside the guest. `sync` writes dirty pages before the drop asks Linux
/// to reclaim the caches. Writing `3` drops the page cache as well as dentries
/// and inodes; `2` leaves inodes pinned by a resident page cache, which keeps
/// their host VirtioFS handles open.
const DROP_CACHES_SCRIPT: &str = "cd / && sync && echo 3 > /proc/sys/vm/drop_caches";

const DROP_OPERATION: &str = "drop Colima guest VirtioFS caches";

struct HandleWarning {
    count: usize,
    message: String,
}

impl Colima {
    /// Ask a managed profile's guest to drop its page, dentry and inode caches
    /// within `timeout`. A non-zero exit comes back as an observed output for the
    /// caller to judge. macOS only.
    pub fn drop_virtiofs_dentry_caches(
        &self,
        profile: &str,
        timeout: Duration,
    ) -> Result<Output, ColimaError> {
        self.drop_virtiofs_dentry_caches_for_os(self.host_os(), profile, timeout)
    }

    pub(super) fn drop_virtiofs_dentry_caches_for_os(
        &self,
        host_os: &str,
        profile: &str,
        timeout: Duration,
    ) -> Result<Output, ColimaError> {
        require_macos_host(host_os, DROP_OPERATION)?;
        self.require_managed(profile, DROP_OPERATION)?;
        let mut command = self.colima_command();
        // Colima passes its host cwd to Lima's guest shell. The helper itself
        // must leave the shared worktree before asking Linux to reclaim it.
        command.current_dir("/").args([
            "ssh",
            "--profile",
            profile,
            "--",
            "sudo",
            "-n",
            "sh",
            "-c",
            DROP_CACHES_SCRIPT,
        ]);
        Invocation::new(command, DROP_OPERATION, timeout)
            .output()
            .map_err(|error| super::invocation_error(error, DROP_OPERATION, timeout))
    }

    /// Release a managed profile's guest VirtioFS references after a teardown.
    /// It makes a best-effort cache drop within [`CACHE_DROP_TIMEOUT`], then
    /// polls surviving handles for up to three seconds after a successful
    /// drop. Warnings describe a failed drop and any handles still present at
    /// the end. Only the caller knows whether its teardown used this profile,
    /// so it decides whether to call this. Off macOS it drops nothing and
    /// returns no warnings.
    pub fn release_virtiofs_references_after_teardown(
        &self,
        profile: &str,
        repo_root: &Path,
    ) -> Vec<String> {
        if self.host_os() != "macos"
            || self
                .require_managed(profile, "release VirtioFS references")
                .is_err()
        {
            return Vec::new();
        }
        let drop_result = self.drop_virtiofs_dentry_caches(profile, CACHE_DROP_TIMEOUT);
        let settle_started = Instant::now();
        let settle_deadline = settle_started + HANDLE_SETTLE_TIMEOUT;
        release_warnings_after_drop(
            profile,
            drop_result,
            || {
                #[cfg(target_os = "macos")]
                {
                    self.surviving_virtiofs_handle_warning_entries(
                        profile,
                        repo_root,
                        settle_deadline,
                    )
                    .into_iter()
                    .map(|(count, message)| HandleWarning { count, message })
                    .collect()
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (repo_root, settle_deadline);
                    Vec::new()
                }
            },
            thread::sleep,
            || settle_started.elapsed(),
            HANDLE_SETTLE_TIMEOUT,
            HANDLE_SETTLE_INTERVAL,
        )
    }
}

fn release_warnings_after_drop(
    profile: &str,
    drop_result: Result<Output, ColimaError>,
    observe: impl FnMut() -> Vec<HandleWarning>,
    wait: impl FnMut(Duration),
    elapsed: impl FnMut() -> Duration,
    timeout: Duration,
    interval: Duration,
) -> Vec<String> {
    let (drop_succeeded, drop_warning) = cache_drop_warning(profile, drop_result);
    let mut warnings = drop_warning.into_iter().collect::<Vec<_>>();
    warnings.extend(settle_handle_warnings(
        drop_succeeded,
        observe,
        wait,
        elapsed,
        timeout,
        interval,
    ));
    warnings
}

fn cache_drop_warning(
    profile: &str,
    result: Result<Output, ColimaError>,
) -> (bool, Option<String>) {
    let detail = match result {
        Ok(output) if output.status.success() => return (true, None),
        Ok(output) => {
            let status = crate::Error::failed("command", output.status).to_string();
            format!(
                "{status}; stderr excerpt: {}",
                stderr_excerpt(&output.stderr)
            )
        }
        Err(ColimaError::Timeout { timeout, .. }) => format!(
            "command timed out after {}; stderr excerpt: unavailable",
            super::runtime::format_timeout_duration(timeout)
        ),
        Err(error) => format!("command failed ({error}); stderr excerpt: unavailable"),
    };

    (
        false,
        Some(format!(
            "[warn] Colima profile `{profile}` could not drop guest VirtioFS caches: {detail}. Teardown continues."
        )),
    )
}

fn stderr_excerpt(stderr: &[u8]) -> String {
    const EXCERPT_LIMIT: usize = 240;
    const INPUT_TAIL_LIMIT: usize = 1024;

    let tail_start = stderr.len().saturating_sub(INPUT_TAIL_LIMIT);
    let tail = &stderr[tail_start..];
    let normalized = String::from_utf8_lossy(tail)
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return "empty".to_owned();
    }

    let excerpt = normalized
        .chars()
        .rev()
        .take(EXCERPT_LIMIT)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    if tail_start > 0 || normalized.chars().count() > EXCERPT_LIMIT {
        format!("…{excerpt}")
    } else {
        excerpt
    }
}

fn settle_handle_warnings(
    drop_succeeded: bool,
    mut observe: impl FnMut() -> Vec<HandleWarning>,
    mut wait: impl FnMut(Duration),
    mut elapsed: impl FnMut() -> Duration,
    timeout: Duration,
    interval: Duration,
) -> Vec<String> {
    let mut latest = observe();
    let initial_count = total_handle_count(&latest);
    if drop_succeeded && initial_count > 0 && !interval.is_zero() {
        loop {
            let spent = elapsed();
            if spent >= timeout {
                break;
            }
            wait(interval.min(timeout - spent));
            if elapsed() >= timeout {
                break;
            }
            latest = observe();
            if total_handle_count(&latest) == 0 {
                break;
            }
        }
    }

    let final_count = total_handle_count(&latest);
    if final_count == 0 {
        return Vec::new();
    }

    let trend = (final_count < initial_count).then(|| {
        format!(
            " Total handle count fell from {initial_count} to {final_count} during the settle window."
        )
    });
    let multiple_processes = latest.len() > 1;
    latest
        .into_iter()
        .map(|warning| {
            let mut message = warning.message;
            if multiple_processes {
                message.push_str(&format!(
                    " Final profile-wide count: {final_count} open VirtioFS handles."
                ));
            }
            if let Some(trend) = &trend {
                message.push_str(trend);
            }
            message
        })
        .collect()
}

fn total_handle_count(warnings: &[HandleWarning]) -> usize {
    warnings.iter().map(|warning| warning.count).sum()
}

#[cfg(test)]
mod tests;
