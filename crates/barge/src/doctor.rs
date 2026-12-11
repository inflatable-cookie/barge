//! `barge doctor`: a read-only drift report over volumes, the layout and every
//! recorded binding. It changes nothing and works on a read-only account.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::Serialize;

use crate::bindings::{
    entry_identity, observe, same_entry, volume_uuid_of, BindingKind, BindingRecord, BindingTarget,
    EntryIdentity, Observed, RecordedVolume,
};
use crate::error::Result;
use crate::init;
use crate::layout::{Class, Layout};
use crate::ram::RamSource;
use crate::root::Straggler;
use crate::volume::{Volume, VolumeState};
use crate::Barge;

/// How many non-root entries doctor names for each area.
const STRAGGLER_EXAMPLES: usize = 5;

/// Everything doctor found, and whether it is all ok.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// True when doctor found no problems.
    pub ok: bool,
    pub volume_reports: Vec<VolumeReport>,
    pub binding_reports: Vec<BindingReport>,
    /// Areas whose recorded folder is missing while their roots sit elsewhere on
    /// the volume: a relocation that stopped between its rename and its record.
    pub misplaced_areas: Vec<MisplacedArea>,
    /// Entries in an area that Barge does not recognize as roots. Barge keeps
    /// them, and maintenance reports them. They are not drift, so they do not
    /// make doctor fail.
    pub straggler_areas: Vec<AreaStragglers>,
    /// Areas whose entries could not be listed, so doctor cannot say what they
    /// hold. Unknown is never reported as empty, so each one makes doctor fail.
    pub unscanned_areas: Vec<UnscannedArea>,
}

/// The entries an area holds that Barge does not recognize as roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AreaStragglers {
    pub area: String,
    /// How many entries of the area are not recognized as roots.
    pub count: usize,
    /// The first few of them, each with the reason it is not recognized.
    pub examples: Vec<Straggler>,
}

/// An area doctor could not list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnscannedArea {
    pub area: String,
    /// Why the listing failed.
    pub reason: String,
}

impl DoctorReport {
    /// How many issues doctor found.
    pub fn problems(&self) -> usize {
        self.volume_reports
            .iter()
            .filter(|volume| !volume.ok())
            .count()
            + self
                .binding_reports
                .iter()
                .filter(|binding| !binding.state.is_ok())
                .count()
            + self.misplaced_areas.len()
            + self.unscanned_areas.len()
    }
}

/// An area whose declared folder is missing while its roots were found at
/// `found`. Nothing repairs it; the report says where the roots are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MisplacedArea {
    pub area: String,
    pub recorded: PathBuf,
    pub found: PathBuf,
}

/// One registered volume.
#[derive(Debug, Clone, Serialize)]
pub struct VolumeReport {
    pub name: String,
    pub mount: PathBuf,
    pub state: VolumeState,
    /// `None` when the volume is absent or another drive is at its mount, so
    /// there is no layout to check.
    pub layout: Option<LayoutReport>,
    /// Whether an attached managed RAM volume enforces ownership. `Some(false)`
    /// is a volume an older Barge created `noowners`: eject it while idle and
    /// the next first use recreates it enforced. `None` for other volumes and
    /// when it is unknown.
    pub owners_enforced: Option<bool>,
}

impl VolumeReport {
    pub fn ok(&self) -> bool {
        matches!(self.state, VolumeState::Present)
            && self.layout.as_ref().is_some_and(LayoutReport::ok)
            && !matches!(self.owners_enforced, Some(false))
    }
}

/// The layout as the volume shows it.
#[derive(Debug, Clone, Serialize)]
pub struct LayoutReport {
    /// Whether the volume record and the account copy agree.
    pub agrees: bool,
    pub classes: Vec<ClassFolder>,
    /// Top-level items at the volume's base that no class or area claims.
    pub unknown: Vec<PathBuf>,
}

impl LayoutReport {
    pub fn ok(&self) -> bool {
        self.agrees && self.classes.iter().all(|class| class.exists)
    }
}

/// One class folder on a volume.
#[derive(Debug, Clone, Serialize)]
pub struct ClassFolder {
    pub class: Class,
    pub path: PathBuf,
    pub exists: bool,
}

/// One recorded binding and what doctor sees now.
#[derive(Debug, Clone, Serialize)]
pub struct BindingReport {
    pub consumer: String,
    pub class: Class,
    pub kind: BindingKind,
    /// The file the binding owns: the link Barge made, or the scratch file in the
    /// repository.
    pub path: PathBuf,
    #[serde(flatten)]
    pub state: BindingState,
}

/// The state of one binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BindingState {
    Ok,
    /// The link still reaches its recorded value inside the class folder, but
    /// the consumer replaced that entry in place, or its volume changed. `bind
    /// adopt` refreshes it. The volume UUIDs are the evidence when they differ,
    /// since the device and inode can match while the volume does not.
    IdentityChanged {
        expected_identity: EntryIdentity,
        observed_identity: EntryIdentity,
        /// The registered volume UUID recorded for the destination, when there is one.
        #[serde(skip_serializing_if = "Option::is_none")]
        expected_volume: Option<String>,
        /// The registered volume UUID the destination sits on now, when it is on one.
        #[serde(skip_serializing_if = "Option::is_none")]
        observed_volume: Option<String>,
    },
    /// The target or its value moved away from what Barge applied.
    Drifted {
        observed: Option<PathBuf>,
        expected: PathBuf,
        reason: String,
    },
    /// A workflow block is there but is not what the layout renders.
    Stale {
        reason: String,
    },
    /// Nothing is at the target.
    Missing,
    /// The class or its volume cannot be reached right now.
    Unavailable {
        reason: String,
    },
}

impl BindingState {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok | Self::IdentityChanged { .. })
    }
}

/// Where a volume is, where its classes sit and which volume it is.
struct Facts {
    state: VolumeState,
    base: PathBuf,
    mount: PathBuf,
    uuid: String,
}

impl Barge {
    /// Report every volume, layout copy and binding. Writes nothing.
    pub fn doctor(&self) -> Result<DoctorReport> {
        let layout = self.layout()?;
        let mut facts = BTreeMap::new();
        let mut volumes = Vec::new();
        for volume in self.volumes()? {
            let state = volume.state()?;
            let report = match state {
                VolumeState::Present => Some(self.layout_report(&layout, &volume)?),
                _ => None,
            };
            let owners_enforced = match (&state, &volume.spec().ram) {
                (VolumeState::Present, Some(ram)) if ram.source == RamSource::Managed => {
                    self.core.os.ram_owners_enforced(&volume.spec().mount)?
                }
                _ => None,
            };
            facts.insert(
                volume.name().to_string(),
                Facts {
                    state: state.clone(),
                    base: volume.base(),
                    mount: volume.spec().mount.clone(),
                    uuid: volume.spec().uuid.clone(),
                },
            );
            volumes.push(VolumeReport {
                name: volume.name().to_string(),
                mount: volume.spec().mount.clone(),
                state,
                layout: report,
                owners_enforced,
            });
        }
        let mut bindings = Vec::new();
        for record in self.bindings().list()? {
            let binding =
                binding_report(&layout, &facts, &record).unwrap_or_else(|error| BindingReport {
                    consumer: record.consumer.clone(),
                    class: record.class,
                    kind: record.kind,
                    path: record.owned_path(),
                    state: BindingState::Unavailable {
                        reason: error.message().to_string(),
                    },
                });
            bindings.push(binding);
        }
        let mut misplaced_areas = Vec::new();
        let mut straggler_areas = Vec::new();
        let mut unscanned_areas = Vec::new();
        for area in self.areas()? {
            if let Some(found) = area.displaced_folder()? {
                misplaced_areas.push(MisplacedArea {
                    area: area.key().label(),
                    recorded: area.volume().base().join(area.record().effective_folder()),
                    found,
                });
            }
            let listing = match area.list_without_bytes() {
                Ok(listing) => listing,
                Err(error) => {
                    unscanned_areas.push(UnscannedArea {
                        area: area.key().label(),
                        reason: error.message().to_string(),
                    });
                    continue;
                }
            };
            if !listing.stragglers.is_empty() {
                straggler_areas.push(AreaStragglers {
                    area: area.key().label(),
                    count: listing.stragglers.len(),
                    examples: listing
                        .stragglers
                        .into_iter()
                        .take(STRAGGLER_EXAMPLES)
                        .collect(),
                });
            }
        }
        let ok = volumes.iter().all(VolumeReport::ok)
            && bindings.iter().all(|binding| binding.state.is_ok())
            && misplaced_areas.is_empty()
            && unscanned_areas.is_empty();
        Ok(DoctorReport {
            ok,
            volume_reports: volumes,
            binding_reports: bindings,
            misplaced_areas,
            straggler_areas,
            unscanned_areas,
        })
    }

    fn layout_report(&self, layout: &Layout, volume: &Volume) -> Result<LayoutReport> {
        let agrees = !self.layout_disagrees(volume.name())?;
        let base = volume.base();
        let mut classes = Vec::new();
        for (class, placement) in &layout.classes {
            if placement.volume != volume.name() {
                continue;
            }
            let path = base.join(&placement.path);
            let exists = fs::metadata(&path)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false);
            classes.push(ClassFolder {
                class: *class,
                path,
                exists,
            });
        }
        let unknown = if base.is_dir() {
            self.survey(volume.name(), false)?
                .into_iter()
                .filter(|item| item.classification == crate::layout::SurveyClassification::Unknown)
                .map(|item| item.path)
                .collect()
        } else {
            Vec::new()
        };
        Ok(LayoutReport {
            agrees,
            classes,
            unknown,
        })
    }
}

fn binding_report(
    layout: &Layout,
    facts: &BTreeMap<String, Facts>,
    record: &BindingRecord,
) -> Result<BindingReport> {
    #[cfg(test)]
    if FAIL_BINDING.with(|flag| flag.replace(false)) {
        return Err(crate::Error::io(
            "cannot inspect",
            &record.owned_path(),
            &std::io::Error::other("injected binding error"),
        ));
    }
    let path = record.owned_path();
    let report = |state| BindingReport {
        consumer: record.consumer.clone(),
        class: record.class,
        kind: record.kind,
        path: path.clone(),
        state,
    };
    if record.kind == BindingKind::Workflow {
        return Ok(report(workflow_state(record)?));
    }
    let Some(placement) = layout.classes.get(&record.class) else {
        return Ok(report(BindingState::Unavailable {
            reason: format!("class {} has no layout", record.class.name()),
        }));
    };
    let Some(volume) = facts.get(&placement.volume) else {
        return Ok(report(BindingState::Unavailable {
            reason: format!("volume {} is not registered", placement.volume),
        }));
    };
    match &volume.state {
        VolumeState::Present => {}
        VolumeState::Absent => {
            return Ok(report(BindingState::Unavailable {
                reason: format!("volume {} is absent", placement.volume),
            }))
        }
        VolumeState::Mismatch { registered, found } => {
            return Ok(report(BindingState::Unavailable {
                reason: format!("volume at the mount is {found}, not the registered {registered}"),
            }))
        }
    }
    let class_folder = volume.base.join(&placement.path);
    let state = match observe(&path)? {
        Observed::Absent => BindingState::Missing,
        observed @ (Observed::Directory { .. } | Observed::File { .. }) => BindingState::Drifted {
            observed: Some(path.clone()),
            expected: record.applied.value.clone(),
            reason: format!("the target is {observed}, not a link"),
        },
        Observed::Link { destination } => {
            let resolved = fs::canonicalize(&path).ok();
            if resolved.as_deref() != Some(record.applied.value.as_path()) {
                BindingState::Drifted {
                    observed: resolved.or(Some(destination)),
                    expected: record.applied.value.clone(),
                    reason: "the link points somewhere else".to_string(),
                }
            } else {
                match fs::canonicalize(&class_folder) {
                    Ok(folder) if !record.applied.value.starts_with(&folder) => {
                        BindingState::Drifted {
                            observed: Some(record.applied.value.clone()),
                            expected: folder,
                            reason: "the applied value is outside the class folder".to_string(),
                        }
                    }
                    Ok(_) => changed_identity(record, volume).unwrap_or(BindingState::Ok),
                    Err(_) => BindingState::Ok,
                }
            }
        }
    };
    Ok(report(state))
}

/// Whether the consumer replaced the destination while the link still resolves
/// to the recorded path, or the destination's volume changed. Legacy records
/// without an identity remain path-only. The volume is registered and present
/// here, so its UUID names the destination when the destination sits on its
/// filesystem.
fn changed_identity(record: &BindingRecord, volume: &Facts) -> Option<BindingState> {
    let expected = record.applied.identity.clone()?;
    let destination = &record.applied.value;
    let observed = entry_identity(destination).ok()?;
    let live_volume = volume_uuid_of(&volume.mount, &volume.uuid, destination);
    let recorded_volume = record.recorded_volume();
    if same_entry(
        expected.clone(),
        recorded_volume,
        observed.clone(),
        live_volume.as_deref(),
    ) {
        return None;
    }
    Some(BindingState::IdentityChanged {
        expected_identity: expected,
        observed_identity: observed,
        expected_volume: recorded_volume
            .and_then(RecordedVolume::uuid)
            .map(str::to_owned),
        observed_volume: live_volume,
    })
}

/// Legacy `workflow` bindings are retired (`AGENTS.local.md` is replaced by the
/// global skill and account scratch defaults). Report any remaining local file,
/// committed pointer line, or workflow record as stale without modifying files.
fn workflow_state(record: &BindingRecord) -> Result<BindingState> {
    let BindingTarget::Workflow {
        repository, file, ..
    } = &record.target
    else {
        return Ok(BindingState::Drifted {
            observed: None,
            expected: record.applied.value.clone(),
            reason: "the record is not a workflow target".to_string(),
        });
    };
    let local_exists = fs::symlink_metadata(repository.join(init::LOCAL_FILE)).is_ok();
    let committed_pointer = init::committed_has_pointer_or_block(repository)?;
    let reason = match (local_exists, committed_pointer) {
        (true, true) => format!(
            "{} is retired and {} still mentions it; run `barge init --remove --path {}` and remove the line from {}",
            init::LOCAL_FILE,
            init::COMMITTED_FILE,
            repository.display(),
            init::COMMITTED_FILE
        ),
        (true, false) => format!(
            "{file} is retired; run `barge init --remove --path {}`",
            repository.display()
        ),
        (false, true) => format!(
            "{} still mentions retired {}; remove it by hand and run `barge init --remove --path {}`",
            init::COMMITTED_FILE,
            init::LOCAL_FILE,
            repository.display()
        ),
        (false, false) => format!(
            "workflow binding for {file} is retired; run `barge init --remove --path {}`",
            repository.display()
        ),
    };
    Ok(BindingState::Stale { reason })
}

#[cfg(test)]
thread_local! { static FAIL_BINDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[test]
    fn binding_error_does_not_abort_doctor() {
        let temp = crate::testing::TempDir::new("doctor-errors").unwrap();
        let mount = temp.folder("mount").unwrap();
        let state = temp.folder("state").unwrap();
        let os = Arc::new(crate::FakeOs::with_volume(
            &mount,
            "11111111-2222-3333-4444-555555555555",
            100,
        ));
        let b = Barge::open_with(state, os, Arc::new(crate::ManualClock::new(1))).unwrap();
        b.register_volume(crate::VolumeRegistration::new("disk", &mount).floor_bytes(0))
            .unwrap();
        b.set_layout(
            Class::Caches,
            crate::Placement {
                volume: "disk".into(),
                path: "caches".into(),
                absent: crate::Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
        let dest = mount.join("caches");
        std::fs::create_dir(&dest).unwrap();
        for name in ["one", "two"] {
            let link = temp.child(name);
            std::os::unix::fs::symlink(&dest, &link).unwrap();
            b.bindings()
                .adopt(&crate::Binding::link(name, Class::Caches, link))
                .unwrap();
        }
        FAIL_BINDING.with(|flag| flag.set(true));
        let report = b.doctor().unwrap();
        assert_eq!(report.binding_reports.len(), 2);
        assert!(
            matches!(&report.binding_reports[0].state, BindingState::Unavailable { reason } if reason.contains("injected binding error"))
        );
        assert!(matches!(report.binding_reports[1].state, BindingState::Ok));
    }
}
