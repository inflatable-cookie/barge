//! Guest maintenance for a managed Colima profile after a teardown: dropping
//! the guest's dentry and inode caches so the VirtioFS references a workspace
//! left behind are released.
//!
//! Maintenance is best effort. A refused, failed or timed-out drop never
//! changes a teardown's outcome, and every helper here refuses a profile the
//! caller did not declare as managed.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use super::runtime::{require_macos_host, ColimaError};
use super::Colima;
use crate::Invocation;

/// Bounds the guest cache drop that follows a teardown.
pub const CACHE_DROP_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs inside the guest. `sync` writes dirty pages before the drop asks Linux
/// to reclaim the caches.
const DROP_CACHES_SCRIPT: &str = "cd / && sync && echo 2 > /proc/sys/vm/drop_caches";

const DROP_OPERATION: &str = "drop Colima guest VirtioFS caches";

impl Colima {
    /// Ask a managed profile's guest to drop its dentry and inode caches within
    /// `timeout`. A non-zero exit comes back as an observed output for the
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
    /// It drops the caches within [`CACHE_DROP_TIMEOUT`], ignoring any failure,
    /// then returns warnings about handles that survived, for the caller to
    /// show. Only the caller knows whether its teardown used this profile, so
    /// it decides whether to call this. Off macOS it drops nothing and returns
    /// no warnings.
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
        let _ = self.drop_virtiofs_dentry_caches(profile, CACHE_DROP_TIMEOUT);
        #[cfg(target_os = "macos")]
        {
            self.surviving_virtiofs_handle_warnings(profile, repo_root)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = repo_root;
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests;
