//! Resource plans for managed profiles, derived from host memory.

#[cfg(target_os = "macos")]
use std::process::Command;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
use crate::Invocation;

use super::ColimaProfileMount;

const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;
#[cfg(target_os = "macos")]
const HOST_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Inclusive GiB bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GibRange {
    /// Smallest value.
    pub min: u64,
    /// Largest value. Equal bounds make the value fixed.
    pub max: u64,
}

impl GibRange {
    /// A range from `min` to `max`, both in GiB.
    pub const fn new(min: u64, max: u64) -> Self {
        Self { min, max }
    }

    /// Clamp without panicking. An inverted range yields `max`, and
    /// [`crate::colima::Colima::with_managed`] refuses inverted ranges anyway.
    fn bound(self, value: u64) -> u64 {
        value.max(self.min).min(self.max)
    }
}

/// A profile Barge manages, with the plan and settings it applies.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ManagedProfile {
    /// Profile name, as Colima knows it.
    pub name: String,
    /// vCPU count. Passed with `--cpu` and written to the config when set.
    pub cpu: Option<u32>,
    /// Memory is a quarter of host memory, rounded up, bounded by this range.
    pub memory_gib: GibRange,
    /// Swap is the memory figure bounded by this range.
    pub swap_gib: GibRange,
    /// Disk for a profile this build creates.
    pub default_disk_gib: u64,
    /// The caller's configured disk. An explicit disk at start still wins.
    pub configured_disk_gib: Option<u64>,
    /// Comment line that marks this profile's swap provision entry, so a later
    /// prepare replaces that entry instead of adding another.
    pub swap_marker: String,
    /// Replace the `mounts` list in `colima.yaml` when set. `None` preserves it.
    pub mounts: Option<Vec<ColimaProfileMount>>,
}

/// The resources a managed profile asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColimaResourcePlan {
    /// Host memory the plan was derived from, when it was known.
    pub host_memory_gib: Option<u64>,
    /// VM memory.
    pub memory_gib: u64,
    /// Swap file size.
    pub swap_gib: u64,
    /// Disk for a newly created profile.
    pub disk_gib: u64,
}

impl ManagedProfile {
    /// Specify a profile's resource bounds and swap provision marker.
    /// Colima chooses the CPU count and keeps existing mounts unless supplied.
    pub fn new(
        name: impl Into<String>,
        memory_gib: GibRange,
        swap_gib: GibRange,
        default_disk_gib: u64,
        swap_marker: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            cpu: None,
            memory_gib,
            swap_gib,
            default_disk_gib,
            configured_disk_gib: None,
            swap_marker: swap_marker.into(),
            mounts: None,
        }
    }

    /// The plan on a host with `host_memory_bytes`. On an unknown host the
    /// memory is the floor, and swap follows the same bounds.
    pub(super) fn plan(
        &self,
        host_memory_bytes: Option<u64>,
        explicit_disk_gib: Option<u64>,
    ) -> ColimaResourcePlan {
        let disk_gib = positive(explicit_disk_gib)
            .or(positive(self.configured_disk_gib))
            .unwrap_or(self.default_disk_gib);
        let (host_memory_gib, memory_gib) = match host_memory_bytes {
            Some(bytes) => (
                Some(bytes_to_gib_floor(bytes).max(1)),
                self.memory_gib.bound(bytes_to_gib_ceil(bytes / 4)),
            ),
            None => (None, self.memory_gib.min),
        };
        ColimaResourcePlan {
            host_memory_gib,
            memory_gib,
            swap_gib: self.swap_gib.bound(memory_gib),
            disk_gib,
        }
    }
}

/// Host memory in bytes from the platform, or `None` when the probe fails.
pub(super) fn detect_host_memory_bytes() -> Option<u64> {
    platform_memory_bytes().or_else(proc_meminfo_bytes)
}

#[cfg(target_os = "macos")]
fn platform_memory_bytes() -> Option<u64> {
    let mut command = Command::new("sysctl");
    command.args(["-n", "hw.memsize"]);
    let output = Invocation::new(command, "sysctl", HOST_PROBE_TIMEOUT)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
}

#[cfg(not(target_os = "macos"))]
fn platform_memory_bytes() -> Option<u64> {
    None
}

fn proc_meminfo_bytes() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|line| line.starts_with("MemTotal:"))?;
    let value_kib = line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u64>().ok())?;
    Some(value_kib.saturating_mul(1024))
}

fn positive(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

fn bytes_to_gib_floor(bytes: u64) -> u64 {
    bytes / BYTES_PER_GIB
}

fn bytes_to_gib_ceil(bytes: u64) -> u64 {
    if bytes == 0 {
        return 0;
    }
    bytes.saturating_add(BYTES_PER_GIB - 1) / BYTES_PER_GIB
}
