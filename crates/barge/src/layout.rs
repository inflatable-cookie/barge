//! Resource classes and the account and volume layout records.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Absent, Barge, Core, Error, Result, VolumeState};

const SCHEMA: &str = "barge.layout/1";

/// The account's authoritative layout record, inside its state directory.
pub(crate) const ACCOUNT_LAYOUT_FILE: &str = "layout.json";
/// A volume's copy of the layout record, relative to its mount.
pub(crate) const VOLUME_LAYOUT_FILE: &str = ".barge/layout.json";

/// The resource classes Barge can place.
///
/// Run evidence is not a class (Tom, 2026-11-18): a tool's run evidence is
/// placed as scratch, `scratch/<tool>/…`, with the tool's own expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Scratch,
    Worktrees,
    Builds,
    Caches,
    Vms,
    Archives,
}

impl Class {
    pub const ALL: [Self; 6] = [
        Self::Scratch,
        Self::Worktrees,
        Self::Builds,
        Self::Caches,
        Self::Vms,
        Self::Archives,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Scratch => "scratch",
            Self::Worktrees => "worktrees",
            Self::Builds => "builds",
            Self::Caches => "caches",
            Self::Vms => "vms",
            Self::Archives => "archives",
        }
    }
}

impl std::str::FromStr for Class {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self> {
        Self::stored(value)?
            .ok_or_else(|| Error::usage(format!("unknown resource class {value:?}")))
    }
}

impl Class {
    /// The class a stored entry names, or `None` for a class this build does not
    /// know.
    ///
    /// A class retired here is still refused rather than read as unknown: a
    /// stored `evidence` placement must be reported, not silently ignored.
    pub(crate) fn stored(value: &str) -> Result<Option<Self>> {
        if value == "evidence" {
            // Retired 2026-11-18: run evidence is scratch, `scratch/<tool>/…`.
            return Err(Error::usage(
                "resource class \"evidence\" was retired; run evidence is placed as scratch",
            ));
        }
        Ok(Self::ALL.into_iter().find(|class| class.name() == value))
    }
}

/// Placement and absent policy of a class. Missing policy defaults to Fail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub volume: String,
    pub path: String,
    #[serde(default = "fail", skip_serializing_if = "is_fail")]
    pub absent: Absent,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: crate::Extra,
}

fn fail() -> Absent {
    Absent::Fail
}
fn is_fail(value: &Absent) -> bool {
    *value == Absent::Fail
}

fn reject_ram_layout(volume: &crate::Volume) -> Result<()> {
    if volume.spec().ram.is_some() {
        return Err(Error::refused(format!(
            "RAM volume {} is reserved for scratch requests",
            volume.name()
        )));
    }
    Ok(())
}

/// Account authority, or the subset recorded on one volume.
///
/// The reader ignores a field it does not know and the writer puts it back, so a
/// consumer pinned to an older Barge keeps working across an additive change
/// ([`crate::extra`]). A class entry this build cannot name is kept verbatim and
/// never placed, rather than failing the whole record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub schema: String,
    pub classes: BTreeMap<Class, Placement>,
    /// Class entries from a newer Barge, kept verbatim so a write puts them back.
    pub unknown_classes: crate::Extra,
    /// Fields this build does not know, kept so a write puts them back.
    pub extra: crate::Extra,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            schema: SCHEMA.to_string(),
            classes: BTreeMap::new(),
            unknown_classes: crate::Extra::new(),
            extra: crate::Extra::new(),
        }
    }
}

impl Serialize for Layout {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mut classes =
            serde_json::Map::with_capacity(self.classes.len() + self.unknown_classes.len());
        for (class, placement) in &self.classes {
            let placement = serde_json::to_value(placement).map_err(serde::ser::Error::custom)?;
            classes.insert(class.name().to_string(), placement);
        }
        for (name, entry) in &self.unknown_classes {
            classes.insert(name.clone(), entry.clone());
        }
        #[derive(serde::Serialize)]
        struct Wire<'a> {
            schema: &'a str,
            classes: serde_json::Map<String, serde_json::Value>,
            /// A flattened, empty map writes no field.
            #[serde(flatten)]
            extra: &'a crate::Extra,
        }
        Wire {
            schema: &self.schema,
            classes,
            extra: &self.extra,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Layout {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            schema: String,
            #[serde(default)]
            classes: BTreeMap<String, serde_json::Value>,
            #[serde(default, flatten)]
            extra: crate::Extra,
        }
        let wire = Wire::deserialize(deserializer)?;
        let mut known = BTreeMap::new();
        let mut unknown_classes = crate::Extra::new();
        for (name, entry) in wire.classes {
            match Class::stored(&name).map_err(serde::de::Error::custom)? {
                Some(class) => {
                    let placement =
                        serde_json::from_value(entry).map_err(serde::de::Error::custom)?;
                    known.insert(class, placement);
                }
                None => {
                    unknown_classes.insert(name, entry);
                }
            }
        }
        Ok(Self {
            schema: wire.schema,
            classes: known,
            unknown_classes,
            extra: wire.extra,
        })
    }
}

impl Layout {
    fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA {
            return Err(Error::unknown_state(format!(
                "unknown layout schema {}",
                self.schema
            )));
        }
        for placement in self.classes.values() {
            crate::state::validate_volume_name("volume name", &placement.volume)?;
            crate::state::validate_relative_path("class path", &placement.path)?;
            if placement.path.is_empty() {
                return Err(Error::usage("class path must not be empty"));
            }
            if let Absent::Fallback { path } = &placement.absent {
                if !path.is_absolute() {
                    return Err(Error::usage("fallback path must be absolute"));
                }
            }
        }
        Ok(())
    }
    pub(crate) fn for_volume(&self, volume: &str) -> Self {
        Self {
            schema: self.schema.clone(),
            classes: self
                .classes
                .iter()
                .filter(|(_, p)| p.volume == volume)
                .map(|(c, p)| (*c, p.clone()))
                .collect(),
            unknown_classes: self
                .unknown_classes
                .iter()
                .filter(|(_, entry)| crate::extra::string_field(entry, "volume") == Some(volume))
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect(),
            // A file's own unknown top-level fields stay in that file: the
            // account copy and the volume's copy are separate documents.
            extra: crate::Extra::new(),
        }
    }

    /// Whether two records place the same classes, ignoring the top-level
    /// fields each file keeps for itself.
    pub(crate) fn same_placements(&self, other: &Self) -> bool {
        self.schema == other.schema
            && self.classes == other.classes
            && self.unknown_classes == other.unknown_classes
    }
}

fn read(path: &Path) -> Result<Option<Layout>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("cannot read", path, &e)),
    };
    let layout: Layout = serde_json::from_slice(&bytes)
        .map_err(|e| Error::unknown_state(format!("cannot parse {}: {e}", path.display())))?;
    layout
        .validate()
        .map_err(|e| Error::unknown_state(format!("invalid {}: {e}", path.display())))?;
    Ok(Some(layout))
}

/// Write one volume's copy, keeping the top-level fields a newer writer put in
/// that copy. The account's own copy is written as it was read.
fn write_volume_record(volume: &crate::Volume, layout: &Layout) -> Result<()> {
    let mount = volume.require_present()?;
    let path = mount.join(VOLUME_LAYOUT_FILE);
    let mut record = layout.clone();
    record.extra = read(&path)?
        .map(|existing| existing.extra)
        .unwrap_or_default();
    write(&path, &record)
}

pub(crate) fn write(path: &Path, layout: &Layout) -> Result<()> {
    layout.validate()?;
    let bytes = serde_json::to_vec_pretty(layout)
        .map_err(|e| Error::unknown_state(format!("cannot encode layout: {e}")))?;
    crate::state::publish(path, &bytes)
}

/// A resolved class path and whether its fallback is in use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResourcePath {
    pub path: PathBuf,
    pub fallback: bool,
}

impl Core {
    /// Read the account layout, without creating state.
    pub(crate) fn account_layout(&self) -> Result<Layout> {
        Ok(read(&self.state.root().join(ACCOUNT_LAYOUT_FILE))?.unwrap_or_default())
    }
}

impl Barge {
    /// Read the account layout, without creating state.
    pub fn layout(&self) -> Result<Layout> {
        self.core.account_layout()
    }

    /// Read a volume's record, after checking the registered volume identity.
    pub fn volume_layout(&self, volume: &str) -> Result<Option<Layout>> {
        let mount = self.volume(volume)?.require_present()?;
        read(&mount.join(VOLUME_LAYOUT_FILE))
    }

    /// Report whether an existing volume record differs from the account copy.
    pub fn layout_disagrees(&self, volume: &str) -> Result<bool> {
        let expected = self.layout()?.for_volume(volume);
        Ok(match self.volume_layout(volume)? {
            Some(record) => !record.same_placements(&expected),
            None => !expected.classes.is_empty(),
        })
    }

    /// Present volumes whose layout record differs from the account copy.
    pub fn layout_disagreements(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for volume in self.volumes()? {
            if matches!(volume.state()?, crate::VolumeState::Present)
                && self.layout_disagrees(volume.name())?
            {
                names.push(volume.name().to_string());
            }
        }
        Ok(names)
    }

    /// Whether a volume offers a layout that this account has not imported.
    pub fn has_unimported_volume_layout(&self, name: &str) -> Result<bool> {
        Ok(self.volume_layout(name)?.is_some()
            && self
                .layout()?
                .classes
                .values()
                .all(|placement| placement.volume != name))
    }

    /// Import an offered record only when this account has no placements for it.
    pub fn import_volume_layout(&self, volume: &str) -> Result<Layout> {
        self.core.ensure_writable()?;
        let _lock = self.core.state.lock()?;
        reject_ram_layout(&self.volume(volume)?)?;
        let mut account = self.layout()?;
        if !account.for_volume(volume).classes.is_empty() {
            return Err(Error::refused(format!(
                "account already has layout for {volume}"
            )));
        }
        let record = self
            .volume_layout(volume)?
            .ok_or_else(|| Error::not_found(format!("no layout record on {volume}")))?;
        for (class, placement) in record.classes {
            if placement.volume != volume || account.classes.contains_key(&class) {
                return Err(Error::refused(format!(
                    "cannot import conflicting class {}",
                    class.name()
                )));
            }
            account.classes.insert(class, placement);
        }
        // A class entry this build cannot name is imported too, so the two
        // records still agree and neither copy drops it.
        for (name, entry) in record.unknown_classes {
            account.unknown_classes.entry(name).or_insert(entry);
        }
        write(&self.state_dir().join(ACCOUNT_LAYOUT_FILE), &account)?;
        Ok(account)
    }

    /// Change one placement; no resource data is moved.
    pub fn set_layout(&self, class: Class, placement: Placement) -> Result<Layout> {
        self.core.ensure_writable()?;
        let _lock = self.core.state.lock()?;
        let mut account = self.layout()?;
        let mut affected = vec![placement.volume.clone()];
        if let Some(old) = account.classes.get(&class) {
            if !affected.contains(&old.volume) {
                affected.push(old.volume.clone());
            }
        }
        for name in &affected {
            let volume = self.volume(name)?;
            reject_ram_layout(&volume)?;
            volume.require_present()?;
            let expected = account.for_volume(name);
            let record = read(&volume.spec().mount.join(VOLUME_LAYOUT_FILE))?;
            if record
                .as_ref()
                .map_or(!expected.classes.is_empty(), |record| {
                    !record.same_placements(&expected)
                })
            {
                return Err(Error::refused(format!("layout record on {name} disagrees with account; resolve it before changing layout")));
            }
        }
        account.classes.insert(class, placement);
        account.validate()?;
        write(&self.state_dir().join(ACCOUNT_LAYOUT_FILE), &account)?;
        #[cfg(test)]
        WRITE_HOOK.with(|hook| {
            let callback = hook.borrow_mut().take();
            if let Some(hook) = callback {
                hook();
            }
        });
        for name in affected {
            write_volume_record(&self.volume(&name)?, &account.for_volume(&name))?;
        }
        Ok(account)
    }

    /// Rewrite one volume record from this account's authoritative layout.
    pub fn repair_volume_layout(&self, name: &str) -> Result<()> {
        self.core.ensure_writable()?;
        reject_ram_layout(&self.volume(name)?)?;
        let _lock = self.core.state.lock()?;
        let account = self.layout()?;
        write_volume_record(&self.volume(name)?, &account.for_volume(name))
    }

    /// Resolve a class on its volume or its explicit fallback.
    pub fn resource_path(&self, class: Class, project: Option<&str>) -> Result<ResourcePath> {
        if let Some(project) = project {
            crate::state::validate_name("project", project)?;
        }
        let layout = self.layout()?;
        let placement = layout
            .classes
            .get(&class)
            .ok_or_else(|| Error::not_found(format!("class {} has no layout", class.name())))?;
        let volume = self.volume(&placement.volume)?;
        let (mut path, fallback) = match volume.state()? {
            VolumeState::Present => (volume.base().join(&placement.path), false),
            VolumeState::Absent => match &placement.absent {
                Absent::Fail => {
                    return Err(Error::refused(format!(
                        "volume {} is absent; attach it at {}",
                        placement.volume,
                        volume.spec().mount.display()
                    )))
                }
                Absent::Fallback { path } => (path.clone(), true),
            },
            // A volume found at the mount that is not the registered one is
            // refused here, naming both UUIDs; there is no fallback for it.
            VolumeState::Mismatch { registered, found } => {
                return Err(crate::volume::identity_refusal(
                    volume.spec(),
                    &registered,
                    &found,
                ))
            }
        };
        if let Some(project) = project {
            path.push(project);
        }
        Ok(ResourcePath { path, fallback })
    }
    /// List top-level items, classifying known placement and area paths.
    pub fn survey(&self, name: &str, with_bytes: bool) -> Result<Vec<SurveyItem>> {
        let volume = self.volume(name)?;
        volume.require_present()?;
        let base = volume.base();
        let layout = self.layout()?;
        let areas = self.core.state.read_areas()?;
        let mut items = Vec::new();
        for entry in fs::read_dir(&base).map_err(|e| Error::io("cannot list", &base, &e))? {
            let entry = entry.map_err(|e| Error::io("cannot list", &base, &e))?;
            let path = entry.path();
            let classification = if entry.file_name() == ".barge" {
                SurveyClassification::Barge
            } else if [
                ".DS_Store",
                ".Spotlight-V100",
                ".fseventsd",
                ".TemporaryItems",
                ".DocumentRevisions-V100",
                ".Trashes",
            ]
            .iter()
            .any(|name| entry.file_name() == *name)
            {
                SurveyClassification::System
            } else if let Some((class, _)) = layout.classes.iter().find(|(_, placement)| {
                placement.volume == name && base.join(&placement.path).starts_with(&path)
            }) {
                SurveyClassification::Class(*class)
            } else if let Some(area) = areas.iter().find(|area| {
                area.volume == name
                    && volume
                        .base()
                        .join(area.effective_folder())
                        .starts_with(&path)
            }) {
                SurveyClassification::Area(format!("{}/{}", area.namespace, area.name))
            } else {
                SurveyClassification::Unknown
            };
            let measured = (with_bytes && classification != SurveyClassification::System)
                .then(|| crate::os::measure_tree(&path));
            let bytes = measured.as_ref().map(|size| size.bytes);
            let bytes_approximate = measured.as_ref().is_some_and(|size| size.approximate);
            items.push(SurveyItem {
                path,
                classification,
                bytes,
                bytes_approximate,
            });
        }
        items.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(items)
    }
}

/// The role of an item in a volume survey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurveyClassification {
    Barge,
    System,
    Class(Class),
    Area(String),
    Unknown,
}

impl std::fmt::Display for SurveyClassification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Barge => f.write_str("barge"),
            Self::System => f.write_str("system"),
            Self::Class(class) => write!(f, "class:{}", class.name()),
            Self::Area(area) => write!(f, "area:{area}"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

impl Serialize for SurveyClassification {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

/// One item in a read-only volume survey.
#[derive(Debug, Clone, Serialize)]
pub struct SurveyItem {
    pub path: PathBuf,
    pub classification: SurveyClassification,
    pub bytes: Option<u64>,
    pub bytes_approximate: bool,
}

#[cfg(test)]
thread_local! {
    static WRITE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FakeOs, ManualClock, VolumeRegistration};
    use std::sync::Arc;

    /// A registered volume named `Builds` at a mount inside a temporary folder.
    fn fixture(label: &str) -> (crate::testing::TempDir, Arc<FakeOs>, Barge, PathBuf) {
        let tmp = crate::testing::TempDir::new(label).unwrap();
        let mount = tmp.folder("mount").unwrap();
        let state = tmp.folder("state").unwrap();
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "11111111-2222-3333-4444-555555555555",
            100,
        ));
        let barge = Barge::open_with(state, os.clone(), Arc::new(ManualClock::new(0))).unwrap();
        barge
            .register_volume(VolumeRegistration::new("Builds", &mount).floor_bytes(0))
            .unwrap();
        (tmp, os, barge, mount)
    }

    #[test]
    fn survey_refuses_a_volume_it_cannot_use() {
        let (_tmp, os, barge, mount) = fixture("survey-absent");
        os.set_uuid(&mount, None);
        let error = barge.survey("Builds", false).unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Refused);
        assert!(error.message().contains("absent"), "{error}");

        os.set_uuid(&mount, Some("99999999-8888-7777-6666-555555555555"));
        let error = barge.survey("Builds", false).unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Refused);
        assert!(error.message().contains("11111111"), "{error}");
    }

    #[test]
    fn survey_reports_a_failure_to_list_the_volume_base() {
        let (_tmp, _os, barge, mount) = fixture("survey-unlistable");
        std::fs::create_dir(mount.join("item")).unwrap();
        std::fs::remove_dir_all(&mount).unwrap();
        let error = barge.survey("Builds", false).unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Io);
        assert!(
            error.message().contains("cannot list"),
            "the failure names what it could not read: {error}"
        );
    }

    #[test]
    fn invalid_layout_and_unknown_schema_are_unknown_state() {
        let tmp = crate::testing::TempDir::new("invalid-layout").unwrap();
        let path = tmp.child("layout.json");
        std::fs::write(&path, br#"{"schema":"barge.layout/1","classes":{"scratch":{"volume":"Builds","path":"../escape"}}}"#).unwrap();
        assert_eq!(
            read(&path).unwrap_err().kind(),
            crate::ErrorKind::UnknownState
        );
        std::fs::write(&path, br#"{"schema":"barge.layout/99","classes":{}}"#).unwrap();
        assert_eq!(
            read(&path).unwrap_err().kind(),
            crate::ErrorKind::UnknownState
        );
    }

    #[test]
    fn a_stored_evidence_class_is_refused_by_name() {
        // Run evidence is scratch since 2026-11-18, so a stored layout that still
        // names the retired class is refused and names it, never misread.
        let tmp = crate::testing::TempDir::new("retired-class").unwrap();
        let path = tmp.child("layout.json");
        std::fs::write(&path, br#"{"schema":"barge.layout/1","classes":{"evidence":{"volume":"Builds","path":"evidence"}}}"#).unwrap();
        let error = read(&path).unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::UnknownState);
        assert!(error.message().contains("evidence"), "{error}");
    }

    #[test]
    fn the_retired_class_name_says_where_evidence_lives_now() {
        let error = "evidence".parse::<Class>().unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Usage);
        assert!(error.message().contains("scratch"), "{error}");
        assert_eq!(
            "scratch".parse::<Class>().unwrap(),
            Class::Scratch,
            "the live class names still parse"
        );
    }

    #[test]
    fn failed_volume_write_can_be_repaired_from_account() {
        let tmp = crate::testing::TempDir::new("layout-repair").unwrap();
        let mount = tmp.folder("mount").unwrap();
        let state = tmp.folder("state").unwrap();
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "11111111-2222-3333-4444-555555555555",
            100,
        ));
        let barge = Barge::open_with(state, os, Arc::new(ManualClock::new(0))).unwrap();
        barge
            .register_volume(VolumeRegistration::new("Builds", &mount).floor_bytes(0))
            .unwrap();
        let path = mount.join(".barge/layout.json");
        let blocked = path.clone();
        WRITE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || std::fs::create_dir_all(blocked).unwrap()))
        });
        assert!(barge
            .set_layout(
                Class::Scratch,
                Placement {
                    volume: "Builds".into(),
                    path: "scratch".into(),
                    absent: Absent::Fail,
                    extra: Default::default(),
                }
            )
            .is_err());
        std::fs::remove_dir(&path).unwrap();
        assert!(barge.layout_disagrees("Builds").unwrap());
        barge.repair_volume_layout("Builds").unwrap();
        assert!(!barge.layout_disagrees("Builds").unwrap());
        barge
            .set_layout(
                Class::Scratch,
                Placement {
                    volume: "Builds".into(),
                    path: "new".into(),
                    absent: Absent::Fail,
                    extra: Default::default(),
                },
            )
            .unwrap();
    }
}
