//! A managed profile's `colima.yaml`: the settings Barge needs, merged into
//! whatever the profile already holds, and the reads that check it.

use std::fs;
use std::path::PathBuf;

use serde_yaml::{Mapping, Number, Value};

use super::plan::{ColimaResourcePlan, ManagedProfile};
use super::state::ManagedColimaProfileDrift;
use super::Colima;
use crate::Error;

/// One host directory a profile's VM shares, at the same guest path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColimaProfileMount {
    /// Host path.
    pub location: PathBuf,
    /// Whether the guest can write to it.
    pub writable: bool,
}

impl Colima {
    /// Write the managed settings into the profile's config, keeping whatever
    /// else it holds. An undeclared profile is left alone. A new profile gets
    /// its disk. An existing one keeps its disk, because a disk can only grow.
    /// macOS only.
    ///
    /// Callers coordinating their own lifecycle must establish that the
    /// profile is idle before writing. For normal bring-up, use
    /// [`Colima::ensure_profile_running`], which performs its own safety checks.
    ///
    /// # Errors
    /// Returns an error if the platform is unsupported or the configuration
    /// cannot be read, parsed, or written.
    pub fn prepare(&self, profile: &str, explicit_disk_gib: Option<u64>) -> Result<(), Error> {
        self.prepare_for_os(std::env::consts::OS, profile, explicit_disk_gib)
    }

    pub(super) fn prepare_for_os(
        &self,
        host_os: &str,
        profile: &str,
        explicit_disk_gib: Option<u64>,
    ) -> Result<(), Error> {
        if host_os != "macos" {
            return Err(Error::InvalidSpec(
                "Colima profile preparation is only supported on macOS",
            ));
        }
        let Some(managed) = self.managed_profile(profile) else {
            return Ok(());
        };
        let plan = managed.plan(self.host_memory_bytes(), explicit_disk_gib);
        let path = self.config_path(profile)?;
        let directory = path
            .parent()
            .ok_or(Error::InvalidSpec("Colima profile has no directory"))?;
        let existed = directory.exists();
        fs::create_dir_all(directory).map_err(|source| Error::Io {
            operation: "create Colima profile directory",
            source,
        })?;
        let existing = if path.is_file() {
            fs::read_to_string(&path).map_err(|source| Error::Io {
                operation: "read Colima profile config",
                source,
            })?
        } else {
            String::new()
        };
        let mut config = if existing.trim().is_empty() {
            Value::Mapping(Mapping::new())
        } else {
            serde_yaml::from_str::<Value>(&existing)
                .map_err(|_| Error::InvalidOutput("Colima profile config is not valid YAML"))?
        };
        let root = config.as_mapping_mut().ok_or(Error::InvalidOutput(
            "Colima profile config is not a YAML mapping",
        ))?;
        self.merge_managed_settings(root, managed, &plan, existed);
        let rendered = serde_yaml::to_string(&config)
            .map_err(|_| Error::InvalidOutput("cannot render Colima profile config"))?;
        fs::write(&path, rendered).map_err(|source| Error::Io {
            operation: "write Colima profile config",
            source,
        })
    }

    /// Managed drift in the profile's own config file. Read-only: the config
    /// is written by [`Colima::prepare`], never by this check.
    pub fn drift(&self, profile: &str) -> Option<ManagedColimaProfileDrift> {
        let path = self.config_path(profile).ok()?;
        let config = fs::read_to_string(path).ok()?;
        self.drift_in_config(profile, Some(&config))
    }

    /// Managed drift in a config's text. Only a declared profile can drift.
    /// An absent memory or agent-forwarding key may belong to a profile Colima
    /// has yet to rewrite. When the caller specifies mounts, a mount list
    /// Barge cannot interpret takes precedence over other drift. An absent
    /// mounts key is read as an empty list.
    pub fn drift_in_config(
        &self,
        profile: &str,
        config: Option<&str>,
    ) -> Option<ManagedColimaProfileDrift> {
        let managed = self.managed_profile(profile)?;
        let parsed = serde_yaml::from_str::<Value>(config?).ok()?;
        let root = parsed.as_mapping()?;
        let mounts_differ = if let Some(expected) = &managed.mounts {
            let Some(actual) = profile_mounts(&parsed) else {
                return Some(ManagedColimaProfileDrift::MountsUnreadable);
            };
            &actual != expected
        } else {
            false
        };
        if let Some(actual) = root.get(key("memory")).and_then(Value::as_u64) {
            let planned = managed.plan(self.host_memory_bytes(), None).memory_gib;
            if actual < planned {
                return Some(ManagedColimaProfileDrift::MemoryBelowPlan {
                    actual_gib: actual,
                    planned_gib: planned,
                });
            }
        }
        let forwarding = ["forwardAgent", "sshAgent"]
            .iter()
            .find_map(|name| root.get(key(name)).and_then(Value::as_bool));
        if forwarding == Some(false) {
            return Some(ManagedColimaProfileDrift::SshAgentForwardingDisabled);
        }
        mounts_differ.then_some(ManagedColimaProfileDrift::MountsDiffer)
    }

    /// The host directories the profile's config shares, or `None` when the
    /// config is unknown. Unknown is never read as "shares nothing".
    pub fn profile_mounts(&self, profile: &str) -> Option<Vec<ColimaProfileMount>> {
        let path = self.config_path(profile).ok()?;
        let config = fs::read_to_string(path).ok()?;
        colima_profile_mounts_in_config(&config)
    }

    /// Whether the profile's config turns on `mountInotify`. Returns `None`
    /// when the config cannot be read or parsed, and `Some(false)` when the
    /// key is absent.
    pub fn profile_mount_inotify(&self, profile: &str) -> Option<bool> {
        let path = self.config_path(profile).ok()?;
        let config = fs::read_to_string(path).ok()?;
        colima_profile_mount_inotify_in_config(&config)
    }

    fn merge_managed_settings(
        &self,
        root: &mut Mapping,
        managed: &ManagedProfile,
        plan: &ColimaResourcePlan,
        existed: bool,
    ) {
        root.insert(key("memory"), number(plan.memory_gib));
        if let Some(cpu) = managed.cpu {
            root.insert(key("cpu"), number(u64::from(cpu)));
        }
        if !existed {
            root.insert(key("disk"), number(plan.disk_gib));
        }
        if let Some(mounts) = &managed.mounts {
            let mounts = mounts.iter().map(|mount| {
                let mut entry = Mapping::new();
                entry.insert(
                    key("location"),
                    Value::String(mount.location.to_string_lossy().into_owned()),
                );
                entry.insert(key("writable"), Value::Bool(mount.writable));
                Value::Mapping(entry)
            });
            root.insert(key("mounts"), Value::Sequence(mounts.collect()));
        }
        // Forward the host SSH agent into the VM so the agent-socket bind
        // mount has a real source path. This matches `colima start
        // --ssh-agent`. Colima 0.10 persists the setting as `forwardAgent`, and
        // older versions read `sshAgent`, so both keys are written.
        root.insert(key("sshAgent"), Value::Bool(true));
        root.insert(key("forwardAgent"), Value::Bool(true));
        // Barge's scoped per-container FS-event relay replaces the profile-wide
        // `mountInotify` daemon, so managed profiles turn it off.
        root.insert(key("mountInotify"), Value::Bool(false));
        upsert_platform_overrides(
            root,
            std::env::consts::OS,
            self.arch.as_deref(),
            self.vm_type.as_deref(),
        );
        upsert_swap_provision(root, &managed.swap_marker, plan.swap_gib);
    }
}

/// Parse a config's `mountInotify` flag. Returns `None` when the YAML cannot
/// be parsed, and `Some(false)` when the key is absent.
pub fn colima_profile_mount_inotify_in_config(config: &str) -> Option<bool> {
    let parsed = serde_yaml::from_str::<Value>(config).ok()?;
    Some(
        parsed
            .get("mountInotify")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )
}

/// Parse a config's `mounts:` list. Colima writes the mapping form, and Lima's
/// short `location[:flags]` form carries the same two facts. A guest path
/// other than the host path is refused rather than guessed at.
pub fn colima_profile_mounts_in_config(config: &str) -> Option<Vec<ColimaProfileMount>> {
    let parsed = serde_yaml::from_str::<Value>(config).ok()?;
    profile_mounts(&parsed)
}

fn profile_mounts(parsed: &Value) -> Option<Vec<ColimaProfileMount>> {
    let Some(entries) = parsed.get("mounts") else {
        return Some(Vec::new());
    };
    entries.as_sequence()?.iter().map(profile_mount).collect()
}

fn profile_mount(entry: &Value) -> Option<ColimaProfileMount> {
    if let Some(raw) = entry.as_str() {
        let (location, flags) = raw.split_once(':').unwrap_or((raw, ""));
        let location = location.trim();
        if location.is_empty() {
            return None;
        }
        return Some(ColimaProfileMount {
            location: PathBuf::from(location),
            writable: flags.split(',').any(|flag| flag.trim() == "w"),
        });
    }
    let location = entry.get("location")?.as_str()?.trim();
    if location.is_empty() {
        return None;
    }
    if let Some(mount_point) = entry.get("mountPoint").and_then(Value::as_str) {
        if mount_point.trim() != location {
            return None;
        }
    }
    Some(ColimaProfileMount {
        location: PathBuf::from(location),
        writable: entry.get("writable").and_then(Value::as_bool) == Some(true),
    })
}

/// The macOS platform keys, written with the same rule as the start flags.
pub(super) fn upsert_platform_overrides(
    root: &mut Mapping,
    host_os: &str,
    arch: Option<&str>,
    vm_type: Option<&str>,
) {
    if host_os != "macos" {
        return;
    }
    if let Some(arch) = arch.map(str::trim).filter(|value| !value.is_empty()) {
        root.insert(key("arch"), Value::String(arch.to_owned()));
    }
    if let Some(vm_type) = vm_type.map(str::trim).filter(|value| !value.is_empty()) {
        root.insert(key("vmType"), Value::String(vm_type.to_owned()));
    }
}

fn upsert_swap_provision(root: &mut Mapping, marker: &str, swap_gib: u64) {
    let provision = root
        .entry(key("provision"))
        .or_insert_with(|| Value::Sequence(Vec::new()));
    if !matches!(provision, Value::Sequence(_)) {
        *provision = Value::Sequence(Vec::new());
    }
    if let Value::Sequence(entries) = provision {
        upsert_swap_entry(entries, marker, swap_gib);
    }
}

fn upsert_swap_entry(entries: &mut Vec<Value>, marker: &str, swap_gib: u64) {
    let script = render_swap_script(marker, swap_gib);
    if let Some(Value::Mapping(existing)) = entries
        .iter_mut()
        .find(|entry| is_swap_entry(entry, marker))
    {
        existing.insert(key("mode"), Value::String("after-boot".to_owned()));
        existing.insert(key("script"), Value::String(script));
        return;
    }
    let mut mapping = Mapping::new();
    mapping.insert(key("mode"), Value::String("after-boot".to_owned()));
    mapping.insert(key("script"), Value::String(script));
    entries.push(Value::Mapping(mapping));
}

fn is_swap_entry(entry: &Value, marker: &str) -> bool {
    entry
        .as_mapping()
        .and_then(|mapping| mapping.get(key("script")))
        .and_then(Value::as_str)
        .is_some_and(|script| script.contains(marker))
}

fn render_swap_script(marker: &str, swap_gib: u64) -> String {
    format!(
        r#"#!/bin/sh
set -eu
{marker}
sudo -n sh -eu <<'MANAGED_SWAP'
swap_gib={swap_gib}
swap_bytes=$((swap_gib * 1024 * 1024 * 1024))
current_bytes=0
if [ -f /swapfile ]; then
  current_bytes=$(stat -c%s /swapfile || echo 0)
fi
if [ "$current_bytes" -ne "$swap_bytes" ]; then
  swapoff /swapfile 2>/dev/null || true
  rm -f /swapfile
  fallocate -l "${{swap_gib}}G" /swapfile 2>/dev/null || dd if=/dev/zero of=/swapfile bs=1M count=$((swap_gib * 1024))
  chmod 600 /swapfile
  mkswap /swapfile
fi
grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
swapon /swapfile
MANAGED_SWAP
"#
    )
}

fn key(name: &str) -> Value {
    Value::String(name.to_owned())
}

fn number(value: u64) -> Value {
    Value::Number(Number::from(value))
}
