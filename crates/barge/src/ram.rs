//! RAM volume declarations, mount ownership and cooperative eject.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    Availability, Barge, Durability, Error, Mode, Os, Result, Volume, VolumeSpec, VolumeState,
};

const MARKER: &str = ".barge-ram-volume";
const FSEVENTS_DIR: &str = ".fseventsd";
const NO_LOG: &str = "no_log";
const MIN_DEFAULT_RESERVE: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RamSource {
    /// Barge creates an APFS RAM disk on macOS.
    Managed,
    /// The operator mounts tmpfs or ramfs on Linux.
    Tmpfs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamSpec {
    pub size_bytes: u64,
    pub source: RamSource,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: crate::Extra,
}

/// A RAM scratch volume. An omitted mount requests managed macOS storage.
#[derive(Debug, Clone)]
pub struct RamRegistration {
    pub name: String,
    pub size_bytes: u64,
    pub mount: Option<PathBuf>,
    pub reserve_bytes: Option<u64>,
}

impl RamSpec {
    pub(crate) fn validate(&self, spec: &VolumeSpec) -> Result<()> {
        if self.size_bytes == 0 || spec.reserve_bytes >= self.size_bytes {
            return Err(Error::usage(format!(
                "RAM volume {} needs a size greater than its {}-byte reserve",
                spec.name, spec.reserve_bytes
            )));
        }
        let id = crate::os::canonical_uuid(&spec.uuid)?;
        let root = ownership_dir(&id);
        if spec.uuid != id
            || spec.availability != Availability::Ephemeral
            || spec.durability != Durability::Expendable
            || spec.floor_bytes != 0
            || !(spec.root_dir.is_empty() || spec.root_dir == root)
            || (self.source == RamSource::Managed
                && !spec.root_dir.is_empty()
                && spec.mount.file_name().and_then(|name| name.to_str()) != Some(&root))
        {
            return Err(Error::usage(format!(
                "invalid RAM volume declaration for {}",
                spec.name
            )));
        }
        Ok(())
    }
}

impl Barge {
    /// Register a RAM volume without mounting it. Repeating the declaration
    /// preserves its identity. Size and mount belong to that declaration.
    pub fn register_ram_volume(&self, registration: RamRegistration) -> Result<Volume> {
        self.core.ensure_writable()?;
        let _lock = self.core.state.lock()?;
        let mut volumes = self.core.state.read_volumes()?;
        let index = volumes
            .iter()
            .position(|spec| spec.name == registration.name);
        let id = match index.map(|index| &volumes[index]) {
            Some(spec) if spec.ram.is_some() => spec.uuid.clone(),
            Some(_) => {
                return Err(Error::refused(format!(
                    "volume {} is already registered as a disk",
                    registration.name
                )))
            }
            None => mint_uuid()?,
        };
        let existing = index.map(|index| &volumes[index]);
        let (source, mount) = match registration.mount {
            Some(mount) => (RamSource::Tmpfs, mount),
            None => (
                RamSource::Managed,
                match existing {
                    Some(spec) => spec.mount.clone(),
                    None => self.short_ram_mount(&volumes)?,
                },
            ),
        };
        let spec = VolumeSpec {
            name: registration.name,
            uuid: id,
            mount,
            root_dir: existing.map_or_else(String::new, |spec| spec.root_dir.clone()),
            availability: Availability::Ephemeral,
            durability: Durability::Expendable,
            reserve_bytes: registration
                .reserve_bytes
                .unwrap_or_else(|| (registration.size_bytes / 4).max(MIN_DEFAULT_RESERVE)),
            floor_bytes: 0,
            ram: Some(RamSpec {
                size_bytes: registration.size_bytes,
                source,
                extra: crate::Extra::new(),
            }),
            extra: crate::Extra::new(),
        };
        spec.validate()?;
        if let Some(index) = index {
            let existing = &volumes[index];
            // The kept unknown fields of each declaration are not part of it.
            let declared =
                |spec: &VolumeSpec| spec.ram.as_ref().map(|ram| (ram.size_bytes, ram.source));
            if declared(existing) != declared(&spec) || existing.mount != spec.mount {
                return Err(Error::refused(format!(
                    "RAM volume {} already has a different size or mount",
                    spec.name
                )));
            }
            if existing.reserve_bytes == spec.reserve_bytes {
                return Ok(Volume::new(self.core.clone(), existing.clone()));
            }
            let mut kept = spec.clone();
            kept.extra = existing.extra.clone();
            if let Some(ram) = &mut kept.ram {
                if let Some(stored) = &existing.ram {
                    ram.extra = stored.extra.clone();
                }
            }
            volumes[index] = kept;
        } else {
            if let Some(other) = volumes.iter().find(|other| other.mount == spec.mount) {
                return Err(Error::refused(format!(
                    "mount {} is already registered as {}",
                    spec.mount.display(),
                    other.name
                )));
            }
            volumes.push(spec.clone());
            volumes.sort_by(|a, b| a.name.cmp(&b.name));
        }
        self.core.state.write_volumes(&volumes)?;
        let stored = volumes
            .into_iter()
            .find(|stored| stored.name == spec.name)
            .ok_or_else(|| Error::unknown_state("registered RAM volume disappeared"))?;
        Ok(Volume::new(self.core.clone(), stored))
    }

    fn short_ram_mount(&self, volumes: &[VolumeSpec]) -> Result<PathBuf> {
        for suffix in 0..1000 {
            let label = if suffix == 0 {
                "barge-ram".to_string()
            } else {
                format!("barge-ram-{suffix}")
            };
            let mount = self.core.os.managed_ram_mount(&label);
            if volumes.iter().any(|volume| volume.mount == mount) {
                continue;
            }
            match fs::symlink_metadata(&mount) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(mount),
                Err(error) => return Err(Error::io("cannot inspect RAM mount", &mount, &error)),
                Ok(_) => continue,
            }
        }
        Err(Error::refused("no short RAM mount name is available"))
    }

    /// Move a managed RAM declaration to a short mount, discarding idle contents.
    pub fn migrate_ram_volume_short(&self, name: &str) -> Result<Volume> {
        self.core.ensure_writable()?;
        let volume = self.volume(name)?;
        let _ram_lock = volume.ram_lock(Mode::Exclusive)?;
        let _state_lock = self.core.state.lock()?;
        let mut volumes = self.core.state.read_volumes()?;
        let index = volumes
            .iter()
            .position(|spec| spec.name == name)
            .ok_or_else(|| Error::refused(format!("volume {name} no longer exists")))?;
        if volumes[index] != *volume.spec() {
            return Err(Error::refused(format!(
                "volume {name} changed during migration"
            )));
        }
        if !matches!(volume.spec().ram.as_ref(), Some(ram) if ram.source == RamSource::Managed) {
            return Err(Error::refused(format!(
                "volume {name} is not a Barge-managed RAM disk"
            )));
        }
        if volume.spec().root_dir.is_empty() {
            return Ok(volume);
        }
        let mount = self.short_ram_mount(&volumes)?;
        self.eject_ram_locked(&volume)?;
        volumes[index].mount = mount;
        volumes[index].root_dir.clear();
        volumes[index].validate()?;
        self.core.state.write_volumes(&volumes)?;
        Ok(Volume::new(self.core.clone(), volumes[index].clone()))
    }

    /// Detach a managed RAM disk when every root is idle and unpinned.
    /// An absent disk is already ejected. Linux mounts belong to the operator.
    pub fn eject_ram_volume(&self, name: &str) -> Result<()> {
        self.core.ensure_writable()?;
        let volume = self.volume(name)?;
        let _lock = volume.ram_lock(Mode::Exclusive)?;
        self.eject_ram_locked(&volume)
    }

    /// Eject with the RAM lock already held.
    ///
    /// An absent disk is already ejected, a held or pinned root refuses it, and
    /// the ownership marker must still name this volume. A caller that needs its
    /// own check to hold against a root appearing takes the lock first, because
    /// a root is created under the same lock.
    pub(crate) fn eject_ram_locked(&self, volume: &Volume) -> Result<()> {
        let name = volume.name();
        if !matches!(volume.spec().ram.as_ref(), Some(ram) if ram.source == RamSource::Managed) {
            return Err(Error::refused(format!(
                "volume {name} is not a Barge-managed RAM disk"
            )));
        }
        match volume.state()? {
            VolumeState::Absent => return Ok(()),
            VolumeState::Present => {}
            VolumeState::Mismatch { .. } => {
                return Err(Error::refused(format!(
                    "RAM volume {name} at {} has an invalid ownership marker",
                    volume.spec().mount.display()
                )))
            }
        }
        for area in self
            .areas()?
            .into_iter()
            .filter(|area| area.volume().name() == name)
        {
            if let Some(root) = area
                .list_without_bytes()?
                .roots
                .into_iter()
                .find(|root| !root.idle_and_unpinned())
            {
                return Err(Error::refused(format!(
                    "RAM volume {name} has a held or pinned root at {}",
                    root.path.display()
                )));
            }
        }
        let mount = &volume.spec().mount;
        let uuid = self
            .core
            .os
            .volume_identity(mount)?
            .filter(|uuid| marker_matches(mount, &volume.spec().uuid, uuid))
            .ok_or_else(|| Error::refused(format!("RAM volume {name} changed before eject")))?;
        self.core.os.eject_ram_disk(mount, &uuid)
    }
}

/// A held RAM volume lock. Dropping it unlocks explicitly instead of merely
/// closing the descriptor: closing alone keeps a `flock` while a forked child
/// still has its copy of the descriptor open before exec, so a parallel
/// test's spawn could keep the volume "busy" after this process let go.
/// RAM locks are never handed to children (unlike [`Hold`](crate::Hold)),
/// so releasing here cannot drop a live inheritance.
#[derive(Debug)]
pub(crate) struct RamLock {
    file: Option<File>,
}

impl Drop for RamLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

impl Volume {
    /// Serializes eject and first-use attachment with RAM area writes.
    pub(crate) fn ram_lock(&self, mode: Mode) -> Result<Option<RamLock>> {
        self.lock_ram(mode, mode == Mode::Shared)
    }

    fn lock_ram(&self, mode: Mode, wait: bool) -> Result<Option<RamLock>> {
        if self.spec().ram.is_none() {
            return Ok(None);
        }
        let path = self
            .core
            .state
            .root()
            .join(format!("ram-{}.lock", self.spec().uuid));
        let file = crate::os::open_lock(&path, "cannot open RAM volume lock")?;
        if !crate::os::flock(&file, mode, wait)? {
            return Err(Error::refused(format!(
                "RAM volume {} is busy",
                self.name()
            )));
        }
        let current = self
            .core
            .state
            .read_volumes()?
            .into_iter()
            .find(|spec| spec.name == self.name());
        if current.as_ref() != Some(self.spec()) {
            return Err(Error::refused(format!(
                "RAM volume {} changed; reopen it",
                self.name()
            )));
        }
        Ok(Some(RamLock { file: Some(file) }))
    }

    pub(crate) fn ensure_ram_mounted(&self) -> Result<()> {
        let Some(ram) = &self.spec().ram else {
            return Ok(());
        };
        self.core.ensure_writable()?;
        if ram.source == RamSource::Managed && self.state()? != VolumeState::Present {
            // Concurrent first use should wait for the publisher. Eject uses a
            // nonblocking probe so an active operation gets a clear refusal.
            // A mount can be visible before its ownership marker is published,
            // so recheck every non-present state under the same lock.
            let _lock = self.lock_ram(Mode::Exclusive, true)?;
            if self.state()? == VolumeState::Absent {
                self.core.os.create_ram_disk(
                    &self.spec().mount,
                    ram.size_bytes,
                    &self.spec().uuid,
                )?;
            }
        }
        let mount = self.require_present()?;
        if ram.source == RamSource::Managed && !fsevents_disabled(&mount) {
            return Err(Error::refused(format!(
                "RAM volume {} has no FSEvents opt-out. Save any needed contents and run `barge volume eject {}` while it is idle. The next use recreates it with FSEvents logging disabled",
                self.name(),
                self.name()
            )));
        }
        Ok(())
    }

    /// Keep a verified mount open across placement to prevent ordinary unmount
    /// between the identity check and path creation.
    pub(crate) fn open_mount(&self) -> Result<File> {
        let mount = self.require_present()?;
        let directory = crate::os::open_directory(&mount)
            .map_err(|error| Error::io("cannot open registered mount", &mount, &error))?;
        self.require_present()?;
        let opened = crate::os::file_identity(&directory)
            .map_err(|error| Error::io("cannot identify open mount", &mount, &error))?;
        let current = crate::os::path_identity(&mount)
            .map_err(|error| Error::io("cannot identify registered mount", &mount, &error))?;
        if current != Some(opened) {
            return Err(Error::refused(format!(
                "volume {} changed during placement",
                self.name()
            )));
        }
        Ok(directory)
    }

    /// Refuse existing symlinks or nested mounts in a scratch path. Missing
    /// directories can be created by the ordinary area machinery.
    pub(crate) fn check_scratch_directory(&self, directory: &Path) -> Result<()> {
        let mount = &self.spec().mount;
        let relative = directory.strip_prefix(mount).map_err(|_| {
            Error::refused(format!(
                "{} is outside volume {}",
                directory.display(),
                self.name()
            ))
        })?;
        let device = crate::os::path_device(mount)
            .map_err(|error| Error::io("cannot inspect mount", mount, &error))?;
        let mut path = mount.clone();
        for component in relative.components() {
            path.push(component);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if crate::os::directory_on_device(&metadata, device) => {}
                Ok(_) => {
                    return Err(Error::refused(format!(
                        "scratch directory {} is a symlink, a non-directory or another filesystem",
                        path.display()
                    )))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(Error::io("cannot inspect scratch directory", &path, &error))
                }
            }
        }
        Ok(())
    }
}

fn fsevents_disabled(mount: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(device) = crate::os::path_device(mount) else {
        return false;
    };
    crate::os::open_marker(&mount.join(FSEVENTS_DIR), NO_LOG)
        .and_then(|file| file.metadata())
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0 && metadata.dev() == device)
}

/// macOS reads the opt-out when it mounts the volume. Publish it before the
/// ownership remount and close both directories so ordinary unmount can proceed.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn remount_without_fsevents(
    mount: &Path,
    root: File,
    remount: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let journal = mount.join(FSEVENTS_DIR);
    match fs::create_dir(&journal) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(Error::io(
                "cannot create FSEvents directory",
                &journal,
                &error,
            ));
        }
    }
    let directory = crate::os::open_directory(&journal)
        .map_err(|error| Error::io("cannot open FSEvents directory", &journal, &error))?;
    let device = |file, path| {
        crate::os::file_identity(file)
            .map(|(device, _)| device)
            .map_err(|error| Error::io("cannot identify directory", path, &error))
    };
    if device(&root, mount)? != device(&directory, &journal)? {
        return Err(Error::refused("FSEvents directory is on another volume"));
    }
    crate::os::create_empty_file_at(&directory, NO_LOG).map_err(|error| {
        Error::io(
            "cannot create FSEvents opt-out",
            &journal.join(NO_LOG),
            &error,
        )
    })?;
    drop(directory);
    drop(root);
    remount()
}

pub(crate) fn state(os: &dyn Os, spec: &VolumeSpec, ram: &RamSpec) -> Result<VolumeState> {
    if ram.source == RamSource::Tmpfs {
        return if os.is_ram_mount(&spec.mount)? {
            Ok(VolumeState::Present)
        } else {
            Ok(VolumeState::Absent)
        };
    }
    match os.volume_identity(&spec.mount)? {
        Some(uuid) if marker_matches(&spec.mount, &spec.uuid, &uuid) => Ok(VolumeState::Present),
        Some(uuid) => Ok(VolumeState::Mismatch {
            registered: spec.uuid.clone(),
            found: uuid,
        }),
        None => match fs::symlink_metadata(&spec.mount) {
            Ok(_) => Ok(VolumeState::Mismatch {
                registered: spec.uuid.clone(),
                found: "unverified mount path".into(),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(VolumeState::Absent),
            Err(error) => Err(Error::io("cannot inspect RAM mount", &spec.mount, &error)),
        },
    }
}

fn ownership_dir(id: &str) -> String {
    format!("barge-ram-{}", id.to_ascii_lowercase())
}

fn mint_uuid() -> Result<String> {
    let id = format!("{}{}", crate::root::mint_id()?, crate::root::mint_id()?);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &id[..8],
        &id[8..12],
        &id[12..16],
        &id[16..20],
        &id[20..]
    )
    .to_ascii_uppercase())
}

fn marker(id: &str, uuid: &str) -> String {
    format!("barge.ram/1\n{id}\n{uuid}\n")
}

fn marker_matches(mount: &Path, id: &str, uuid: &str) -> bool {
    let Ok(file) = crate::os::open_marker(mount, MARKER) else {
        return false;
    };
    let expected = marker(id, uuid);
    let mut bytes = Vec::new();
    file.metadata().is_ok_and(|metadata| metadata.is_file())
        && file
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
        && bytes == expected.as_bytes()
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn write_marker(mount: &Path, id: &str, uuid: &str) -> Result<()> {
    use std::io::Write;

    let path = mount.join(MARKER);
    let mut file = File::create_new(&path)
        .map_err(|error| Error::io("cannot create RAM ownership marker", &path, &error))?;
    file.write_all(marker(id, uuid).as_bytes())
        .map_err(|error| Error::io("cannot write RAM ownership marker", &path, &error))
}

#[cfg(test)]
mod tests;
