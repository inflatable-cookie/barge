//! Volumes: a registered external volume, its identity check and its space
//! policy.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::area::AreaStatus;
use crate::error::{Error, Result};
use crate::os::canonical_identity;
use crate::state::validate_relative_path;
use crate::{Barge, Core};

/// The schema name of `volumes.json`.
pub const VOLUMES_SCHEMA: &str = "barge.volumes/1";

/// The floor that refuses work when it is set explicitly and nothing idle is
/// left to evict.
pub const DEFAULT_FLOOR_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Whether a volume is expected to stay attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Permanent,
    Ephemeral,
}

/// Whether the data on a volume can be rebuilt and pruned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Durability {
    Expendable,
    Kept,
}

/// A registered volume as it is stored in `volumes.json`.
///
/// The reader ignores a field it does not know and the writer puts it back, so a
/// consumer pinned to an older Barge keeps working across an additive change
/// ([`crate::extra`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSpec {
    pub name: String,
    /// The filesystem UUID for a disk, or Barge's stable identity for RAM.
    pub uuid: String,
    pub mount: PathBuf,
    /// Folder inside the mount that holds Barge's areas; `""` is the mount root.
    pub root_dir: String,
    pub availability: Availability,
    pub durability: Durability,
    /// Disk prune target, or minimum free bytes for RAM scratch placement.
    pub reserve_bytes: u64,
    /// Below this, `admit` refuses once nothing idle is left.
    pub floor_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ram: Option<crate::ram::RamSpec>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: crate::Extra,
}

impl VolumeSpec {
    /// Validate every stored field before the record is used as truth.
    pub fn validate(&self) -> Result<()> {
        self.validate_common()?;
        canonical_identity(&self.uuid)?;
        if let Some(ram) = &self.ram {
            ram.validate(self)?;
        }
        Ok(())
    }

    /// Validate a registration whose identity is read at the mount when empty.
    fn validate_pending(&self) -> Result<()> {
        self.validate_common()?;
        if !self.uuid.is_empty() {
            canonical_identity(&self.uuid)?;
        }
        Ok(())
    }

    fn validate_common(&self) -> Result<()> {
        crate::state::validate_volume_name("volume name", &self.name)?;
        if !self.mount.is_absolute() {
            return Err(Error::usage(format!(
                "volume {} mount {} is not absolute",
                self.name,
                self.mount.display()
            )));
        }
        validate_relative_path("volume root_dir", &self.root_dir)?;
        if self.floor_bytes > 0 && self.reserve_bytes > 0 && self.floor_bytes > self.reserve_bytes {
            return Err(Error::usage(format!(
                "volume {} floor {} is above its reserve {}",
                self.name, self.floor_bytes, self.reserve_bytes
            )));
        }
        Ok(())
    }

    /// The folder inside the mount that holds this volume's areas.
    pub fn base(&self) -> PathBuf {
        if self.root_dir.is_empty() {
            self.mount.clone()
        } else {
            self.mount.join(&self.root_dir)
        }
    }
}

/// A caller's request to register or update a volume. The identity is read at
/// the mount when the caller does not supply it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeRegistration {
    pub name: String,
    pub uuid: Option<String>,
    pub mount: PathBuf,
    pub root_dir: String,
    pub availability: Availability,
    pub durability: Durability,
    pub reserve_bytes: u64,
    pub floor_bytes: u64,
}

impl VolumeRegistration {
    /// A permanent, expendable volume at `mount` with the default floor.
    pub fn new(name: impl Into<String>, mount: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            uuid: None,
            mount: mount.into(),
            root_dir: String::new(),
            availability: Availability::Permanent,
            durability: Durability::Expendable,
            reserve_bytes: 0,
            floor_bytes: DEFAULT_FLOOR_BYTES,
        }
    }

    pub fn uuid(mut self, uuid: Option<impl Into<String>>) -> Self {
        self.uuid = uuid.map(Into::into);
        self
    }

    pub fn root_dir(mut self, root_dir: impl Into<String>) -> Self {
        self.root_dir = root_dir.into();
        self
    }

    pub fn availability(mut self, availability: Availability) -> Self {
        self.availability = availability;
        self
    }

    pub fn durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    pub fn reserve_bytes(mut self, reserve_bytes: u64) -> Self {
        self.reserve_bytes = reserve_bytes;
        self
    }

    pub fn floor_bytes(mut self, floor_bytes: u64) -> Self {
        self.floor_bytes = floor_bytes;
        self
    }

    pub(crate) fn into_spec(self) -> Result<VolumeSpec> {
        let uuid = match self.uuid {
            Some(uuid) if !uuid.trim().is_empty() => canonical_identity(&uuid)?,
            _ => String::new(),
        };
        let spec = VolumeSpec {
            name: self.name,
            uuid,
            mount: self.mount,
            root_dir: self.root_dir,
            availability: self.availability,
            durability: self.durability,
            reserve_bytes: self.reserve_bytes,
            floor_bytes: self.floor_bytes,
            ram: None,
            extra: crate::Extra::new(),
        };
        spec.validate_pending()?;
        Ok(spec)
    }
}

/// What Barge finds at a registered volume's mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VolumeState {
    /// The registered UUID is at the registered mount.
    Present,
    /// Nothing is mounted, or its identity cannot be read.
    Absent,
    /// A different volume is at the registered mount.
    Mismatch { registered: String, found: String },
}

/// A registered volume with the platform seam Barge checks it through.
#[derive(Debug, Clone)]
pub struct Volume {
    pub(crate) core: Core,
    spec: VolumeSpec,
}

impl Volume {
    pub(crate) fn new(core: Core, spec: VolumeSpec) -> Self {
        Self { core, spec }
    }

    pub fn spec(&self) -> &VolumeSpec {
        &self.spec
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    /// The folder inside the mount that holds this volume's areas.
    pub fn base(&self) -> PathBuf {
        self.spec.base()
    }

    /// Check the volume identity at the registered mount.
    pub fn state(&self) -> Result<VolumeState> {
        if let Some(ram) = &self.spec.ram {
            return crate::ram::state(&*self.core.os, &self.spec, ram);
        }
        let found = self.core.os.volume_identity(&self.spec.mount)?;
        Ok(match found {
            Some(found) if found.eq_ignore_ascii_case(&self.spec.uuid) => VolumeState::Present,
            Some(found) => VolumeState::Mismatch {
                registered: self.spec.uuid.clone(),
                found,
            },
            None => VolumeState::Absent,
        })
    }

    /// Return the mount, refusing an absent volume or a different one.
    pub fn require_present(&self) -> Result<PathBuf> {
        match self.state()? {
            VolumeState::Present => Ok(self.spec.mount.clone()),
            VolumeState::Absent => Err(absent_refusal(&self.spec)),
            VolumeState::Mismatch { registered, found } => {
                Err(identity_refusal(&self.spec, &registered, &found))
            }
        }
    }

    /// Free bytes at the mount.
    pub fn free_bytes(&self) -> Result<u64> {
        let mount = self.require_present()?;
        self.core.os.free_bytes(&mount)
    }
}

/// The refusal for a volume that is attached somewhere else, or not at all.
pub(crate) fn absent_refusal(spec: &VolumeSpec) -> Error {
    if spec.ram.is_some() {
        return Error::refused(format!(
            "RAM volume {} is absent at {}",
            spec.name,
            spec.mount.display()
        ));
    }
    Error::refused(format!(
        "volume {} is absent; attach it at {}",
        spec.name,
        spec.mount.display()
    ))
}

/// The refusal for a volume whose identity is not the registered one.
pub(crate) fn identity_refusal(spec: &VolumeSpec, registered: &str, found: &str) -> Error {
    Error::refused(format!(
        "volume at {} is {found}, not the registered {registered}; refusing to use it",
        spec.mount.display()
    ))
}

/// What forgetting a volume registration forgot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeRemoval {
    /// The volume's registered name.
    pub name: String,
    /// Whether a managed RAM disk was ejected before the record was forgotten.
    pub ejected: bool,
    /// Area declarations forgotten with the volume, as `<namespace>/<area>`.
    pub areas: Vec<String>,
}

/// One volume in the status document.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeStatus {
    #[serde(flatten)]
    pub spec: VolumeSpec,
    pub state: VolumeState,
    pub free_bytes: Option<u64>,
    pub areas: Vec<AreaStatus>,
}

impl Barge {
    /// Register a volume, reading its identity at the mount when the caller did
    /// not supply one.
    pub fn register_volume(&self, registration: VolumeRegistration) -> Result<Volume> {
        self.core.ensure_writable()?;
        let mut spec = registration.into_spec()?;
        let _lock = self.core.state.lock()?;
        let mut stored = self.core.state.read_volumes()?;
        if let Some(ram) = stored.iter().find(|existing| {
            existing.ram.is_some() && (existing.name == spec.name || existing.mount == spec.mount)
        }) {
            return Err(Error::refused(format!(
                "RAM volume {} is already registered at {}",
                ram.name,
                ram.mount.display()
            )));
        }
        let found = match self.core.os.volume_identity(&spec.mount)? {
            Some(found) => found,
            None => {
                return Err(Error::refused(format!(
                    "cannot read a volume identity at {}; mount the volume first",
                    spec.mount.display()
                )))
            }
        };
        if !spec.uuid.is_empty() && !spec.uuid.eq_ignore_ascii_case(&found) {
            return Err(Error::refused(format!(
                "volume at {} is {found}, not the declared {}",
                spec.mount.display(),
                spec.uuid
            )));
        }
        spec.uuid = found;
        for existing in &stored {
            if existing.name != spec.name && existing.uuid.eq_ignore_ascii_case(&spec.uuid) {
                return Err(Error::refused(format!(
                    "volume identity {} is already registered as {}",
                    spec.uuid, existing.name
                )));
            }
        }
        match stored
            .iter()
            .position(|existing| existing.name == spec.name)
        {
            Some(index) => {
                if !stored[index].uuid.eq_ignore_ascii_case(&spec.uuid) {
                    return Err(Error::refused(format!(
                        "volume {} is registered as {}, not {}",
                        spec.name, stored[index].uuid, spec.uuid
                    )));
                }
                // Re-registering a volume refreshes the fields this call knows and
                // keeps the ones a newer writer added.
                spec.extra = stored[index].extra.clone();
                stored[index] = spec.clone();
            }
            None => stored.push(spec.clone()),
        }
        stored.sort_by(|left, right| left.name.cmp(&right.name));
        self.core.state.write_volumes(&stored)?;
        Ok(Volume::new(self.core.clone(), spec))
    }

    /// The classes the account layout places on `volume`, in name order.
    fn classes_on(&self, volume: &str) -> Result<Vec<String>> {
        let layout = self.layout()?;
        let mut classes = layout
            .classes
            .iter()
            .filter(|(_, placement)| placement.volume == volume)
            .map(|(class, _)| class.name().to_string())
            .collect::<Vec<_>>();
        // A class this build cannot name is placed by the field a newer writer
        // put in its entry, which is how `for_volume` reads one too.
        classes.extend(
            layout
                .unknown_classes
                .iter()
                .filter(|(_, entry)| crate::extra::string_field(entry, "volume") == Some(volume))
                .map(|(class, _)| class.clone()),
        );
        classes.sort();
        Ok(classes)
    }

    /// Every root in an area on `volume`, with the area that owns it.
    fn roots_on(&self, volume: &str) -> Result<Vec<(String, crate::RootInfo)>> {
        let mut roots = Vec::new();
        for area in self.areas()? {
            if area.record().volume != volume {
                continue;
            }
            let label = area.key().label();
            for root in area.list_without_bytes()?.roots {
                roots.push((label.clone(), root));
            }
        }
        Ok(roots)
    }

    /// Refuse a removal while any root exists on `volume`, naming each one.
    fn refuse_roots_on(&self, volume: &str) -> Result<()> {
        let roots = self.roots_on(volume)?;
        if roots.is_empty() {
            return Ok(());
        }
        Err(Error::refused(format!(
            "volume {volume} holds {}; evict or prune {} before removing the volume",
            root_list(&roots),
            if roots.len() == 1 { "it" } else { "them" },
        )))
    }

    /// Forget a registered volume and the declarations that name it.
    ///
    /// It refuses, naming what is there, while the layout places a class on the
    /// volume and while any root exists in an area on it, held, pinned or idle.
    /// A forgotten idle root would be untracked data, and an area record left
    /// naming a volume that is gone makes `volume list` and `status` refuse the
    /// whole account, so evict or prune the roots first and move the classes.
    ///
    /// The areas on the volume hold no roots at that point, so their
    /// declarations are forgotten with the volume record. A managed RAM disk is
    /// ejected before the record goes, with the RAM lock held across the final
    /// root check so no root can appear on the disk it discards; a tmpfs mount
    /// belongs to the operator and stays attached. Removal never deletes data.
    pub fn remove_volume(&self, name: &str) -> Result<VolumeRemoval> {
        self.core.ensure_writable()?;
        let volume = self.volume(name)?;
        // Nothing is touched until the record can actually go.
        let placed = self.classes_on(name)?;
        if !placed.is_empty() {
            return Err(Error::refused(format!(
                "volume {name} still holds {}; place it on another volume before removing this one",
                class_list(&placed)
            )));
        }
        self.refuse_roots_on(name)?;
        let mut ejected = false;
        if matches!(
            volume.spec().ram.as_ref(),
            Some(ram) if ram.source == crate::RamSource::Managed
        ) {
            // Hold the RAM lock across the check and the eject: a root is
            // created under this same lock, so none can appear on the disk the
            // eject discards. A tmpfs mount belongs to the operator, so only
            // the record is forgotten for one of those.
            let _ram = volume.ram_lock(crate::Mode::Exclusive)?;
            self.refuse_roots_on(name)?;
            self.eject_ram_locked(&volume)?;
            ejected = true;
        }
        let _lock = self.core.state.lock()?;
        // An area could have been declared and given a root while this ran, so
        // the refusal is repeated under the account lock before anything is
        // written.
        self.refuse_roots_on(name)?;
        let areas: Vec<crate::Area> = self
            .areas()?
            .into_iter()
            .filter(|area| area.record().volume == name)
            .collect();
        let mut stored = self.core.state.read_volumes()?;
        let Some(index) = stored.iter().position(|spec| spec.name == name) else {
            return Err(Error::not_found(format!("volume {name} is not registered")));
        };
        let spec = stored.remove(index);
        // The volume record first: a reader then sees the areas gone with the
        // volume that gave them meaning, never the other way round.
        self.core.state.write_volumes(&stored)?;
        let mut forgotten = Vec::with_capacity(areas.len());
        for area in &areas {
            self.core.state.remove_area(&area.key())?;
            forgotten.push(area.key().label());
        }
        Ok(VolumeRemoval {
            name: spec.name,
            ejected,
            areas: forgotten,
        })
    }
}

/// A refusal names up to three roots and counts the rest.
fn root_list(roots: &[(String, crate::RootInfo)]) -> String {
    /// How many roots a refusal names before it counts the rest.
    const SHOWN: usize = 3;

    let count = roots.len();
    let noun = if count == 1 { "root" } else { "roots" };
    let shown = roots
        .iter()
        .take(SHOWN)
        .map(|(area, root)| {
            format!(
                "{} at {} in area {area}",
                root_state(root),
                root.path.display()
            )
        })
        .collect::<Vec<_>>();
    let mut list = format!("{count} {noun}: {}", shown.join(", "));
    if count > SHOWN {
        list.push_str(&format!(" and {} more", count - SHOWN));
    }
    list
}

/// What kind of root is in the way: held, pinned or idle.
fn root_state(root: &crate::RootInfo) -> &'static str {
    match (root.held, root.pinned) {
        (true, true) => "a held and pinned root",
        (true, false) => "a held root",
        (false, true) => "a pinned root",
        (false, false) => "an idle root",
    }
}

/// `class caches`, `classes caches and vms`, or a comma-separated list.
fn class_list(classes: &[String]) -> String {
    match classes {
        [one] => format!("class {one}"),
        [first, second] => format!("classes {first} and {second}"),
        many => format!("classes {}", many.join(", ")),
    }
}
