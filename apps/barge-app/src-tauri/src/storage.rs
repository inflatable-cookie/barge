//! Read-only storage projection for the app renderer and menu bar.

use std::time::Duration;

use barge::{
    AreaStatus, Availability, Barge, Clock, Durability, MaintainCancel, MaintainOptions,
    MaintainReport, PruneReport, RamSource, RootInfo, StragglerMode, SystemClock, UsageKind,
    VolumeState,
};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Present,
    Absent,
    Mismatch,
}

impl From<&VolumeState> for Presence {
    fn from(state: &VolumeState) -> Self {
        match state {
            VolumeState::Present => Self::Present,
            VolumeState::Absent => Self::Absent,
            VolumeState::Mismatch { .. } => Self::Mismatch,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeSummary {
    pub name: String,
    pub presence: Presence,
    pub free_bytes: Option<u64>,
    pub is_ram: bool,
    pub reserve_bytes: u64,
    pub floor_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiskVolumeView {
    pub name: String,
    pub mount: String,
    pub presence: Presence,
    pub free_bytes: Option<u64>,
    pub reserve_bytes: u64,
    pub floor_bytes: u64,
    pub availability: &'static str,
    pub durability: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RamVolumeView {
    pub name: String,
    pub mount: String,
    pub presence: Presence,
    pub size_bytes: u64,
    pub free_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub reserve_bytes: u64,
    pub source: &'static str,
}

#[derive(Debug, Serialize)]
pub struct AreaView {
    pub status: AreaStatus,
    pub roots: Vec<RootInfo>,
    pub scratch: bool,
}

pub fn areas(barge: &Barge, measure_missing: bool) -> barge::Result<Vec<AreaView>> {
    barge
        .areas()?
        .into_iter()
        .map(|area| {
            let (status, listing) = area.status_with_roots(measure_missing)?;
            Ok(AreaView {
                status,
                roots: listing.roots,
                scratch: area.is_scratch(),
            })
        })
        .collect()
}

/// One read-only preview pass: its report, a skipped policy, or its failure.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PreviewPass<T> {
    Ready { report: T },
    Skipped { reason: &'static str },
    Failed { error: String },
}

impl<T> From<barge::Result<T>> for PreviewPass<T> {
    fn from(result: barge::Result<T>) -> Self {
        match result {
            Ok(report) => Self::Ready { report },
            Err(error) => Self::Failed {
                error: error.to_string(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct VolumePreview {
    volume: String,
    #[serde(flatten)]
    pass: PreviewPass<PruneReport>,
}

/// The prune half of the cleanup preview. It never walks housekeeping trees, so
/// the renderer can show these results while housekeeping runs separately.
#[derive(Debug, Serialize)]
pub struct CleanupPreview {
    prune: Vec<VolumePreview>,
}

pub fn cleanup_preview(barge: &Barge) -> barge::Result<CleanupPreview> {
    let prune = barge
        .volumes()?
        .into_iter()
        .map(|volume| {
            let name = volume.name();
            let pass = match volume.state() {
                Ok(VolumeState::Present) => barge.prune(name, true).into(),
                Ok(VolumeState::Absent) => PreviewPass::Skipped {
                    reason: "Volume absent",
                },
                Ok(VolumeState::Mismatch { .. }) => PreviewPass::Skipped {
                    reason: "Mount mismatch",
                },
                Err(error) => Err(error).into(),
            };
            VolumePreview {
                volume: name.to_owned(),
                pass,
            }
        })
        .collect();
    Ok(CleanupPreview { prune })
}

/// A cancellable housekeeping dry run, separate from the prune preview.
pub type HousekeepingPreview = PreviewPass<MaintainReport>;

pub fn housekeeping_preview(barge: &Barge, cancel: &MaintainCancel) -> HousekeepingPreview {
    barge
        .maintain_config()
        .and_then(|config| {
            let mut options = MaintainOptions::new().dry_run(true);
            if let Some(budget) = config.budget_s {
                options = options.budget(Duration::from_secs(budget));
            }
            barge.maintain_with_cancel(options, cancel)
        })
        .into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MaintainRunView {
    pub finished_unix_ms: u64,
    pub reclaimed_bytes: u64,
    pub reclaimed_entries: usize,
    pub complete: bool,
    pub error: Option<String>,
    pub straggler_mode: Option<StragglerMode>,
    pub straggler_count: Option<usize>,
    pub straggler_bytes: Option<u64>,
    pub straggler_bytes_approximate: bool,
    pub straggler_pending_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HousekeepingView {
    pub last_run: Option<MaintainRunView>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UsageView {
    pub volumes: Vec<VolumeUsageView>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeUsageView {
    pub name: String,
    pub scanning: bool,
    pub entries: Vec<UsageEntryView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageEntryView {
    pub path: String,
    pub kind: UsageKind,
    pub bytes: u64,
    pub measured_at: u64,
    pub complete: bool,
    pub stale: bool,
    pub candidate: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StorageOverview {
    pub volumes: Vec<DiskVolumeView>,
    pub ram_volumes: Vec<RamVolumeView>,
    pub housekeeping: HousekeepingView,
    pub usage: UsageView,
}

/// Inspect registered volumes without acquiring a Barge write lock or creating state.
pub fn volumes(barge: &Barge) -> barge::Result<Vec<VolumeSummary>> {
    barge
        .volumes()?
        .into_iter()
        .map(|volume| {
            let (presence, free_bytes) = match volume.state()? {
                VolumeState::Present => (Presence::Present, Some(volume.free_bytes()?)),
                VolumeState::Absent => (Presence::Absent, None),
                VolumeState::Mismatch { .. } => (Presence::Mismatch, None),
            };
            Ok(VolumeSummary {
                name: volume.name().to_owned(),
                presence,
                free_bytes,
                is_ram: volume.spec().ram.is_some(),
                reserve_bytes: volume.spec().reserve_bytes,
                floor_bytes: volume.spec().floor_bytes,
            })
        })
        .collect()
}

/// Inspect disk and RAM volume use and the last housekeeping run without writing state.
pub fn overview(barge: &Barge) -> barge::Result<StorageOverview> {
    let registered = barge.volumes()?;
    let now = SystemClock::new().now_unix_ms();
    let mut usage = UsageView::default();
    let cache = barge.usage().unwrap_or_else(|error| {
        usage.error = Some(error.to_string());
        None
    });
    let mut volumes = Vec::new();
    let mut ram_volumes = Vec::new();

    for volume in registered {
        let spec = volume.spec();
        let presence = Presence::from(&volume.state()?);
        let free_bytes = if presence == Presence::Present {
            Some(volume.free_bytes()?)
        } else {
            None
        };
        if let Some(measured) = cache.as_ref().and_then(|cache| cache.volume(spec)) {
            usage.volumes.push(VolumeUsageView {
                name: measured.name.clone(),
                scanning: measured.progress.is_some(),
                entries: measured
                    .entries
                    .iter()
                    .take(5)
                    .map(|row| UsageEntryView {
                        path: row.path.clone(),
                        kind: row.kind,
                        bytes: row.bytes,
                        measured_at: row.measured_at,
                        complete: row.complete,
                        stale: row.stale_at(now),
                        candidate: row.cleanup_candidate_at(now),
                    })
                    .collect(),
            });
        }
        if let Some(ram) = &spec.ram {
            let used_bytes = free_bytes.map(|free| ram.size_bytes.saturating_sub(free));
            ram_volumes.push(RamVolumeView {
                name: spec.name.clone(),
                mount: spec.mount.display().to_string(),
                presence,
                size_bytes: ram.size_bytes,
                free_bytes,
                used_bytes,
                reserve_bytes: spec.reserve_bytes,
                source: match ram.source {
                    RamSource::Managed => "managed",
                    RamSource::Tmpfs => "tmpfs",
                },
            });
        } else {
            volumes.push(DiskVolumeView {
                name: spec.name.clone(),
                mount: spec.mount.display().to_string(),
                presence,
                free_bytes,
                reserve_bytes: spec.reserve_bytes,
                floor_bytes: spec.floor_bytes,
                availability: match spec.availability {
                    Availability::Permanent => "permanent",
                    Availability::Ephemeral => "ephemeral",
                },
                durability: match spec.durability {
                    Durability::Expendable => "expendable",
                    Durability::Kept => "kept",
                },
            });
        }
    }

    let housekeeping = match barge.last_maintain() {
        Ok(last_run) => HousekeepingView {
            last_run: last_run.map(|run| MaintainRunView {
                finished_unix_ms: run.finished_unix_ms,
                reclaimed_bytes: run.reclaimed_bytes,
                reclaimed_entries: run.reclaimed_entries,
                complete: run.complete,
                error: run.error,
                straggler_mode: run.straggler_mode,
                straggler_count: run.straggler_count,
                straggler_bytes: run.straggler_bytes,
                straggler_bytes_approximate: run.straggler_bytes_approximate,
                straggler_pending_count: run.straggler_pending_count,
            }),
            error: None,
        },
        Err(error) => HousekeepingView {
            last_run: None,
            error: Some(error.to_string()),
        },
    };

    Ok(StorageOverview {
        volumes,
        ram_volumes,
        housekeeping,
        usage,
    })
}

#[cfg(test)]
mod tests {
    use barge::{
        testing::TempDir, AreaSpec, FakeOs, ManualClock, Mode, RamRegistration, VolumeRegistration,
    };
    use std::sync::Arc;

    use super::*;

    #[test]
    fn empty_account_does_not_create_state() {
        let fixture = TempDir::new("app-empty").unwrap();
        let state = fixture.child("missing");
        let account = Barge::open_read_only_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(0)),
        )
        .unwrap();
        assert!(volumes(&account).unwrap().is_empty());
        assert_eq!(overview(&account).unwrap(), StorageOverview::default());
        assert!(areas(&account, true).unwrap().is_empty());
        let preview = cleanup_preview(&account).unwrap();
        assert!(preview.prune.is_empty());
        assert!(matches!(
            housekeeping_preview(&account, &MaintainCancel::new()),
            PreviewPass::Ready { .. }
        ));
        assert!(!state.exists());
    }

    #[test]
    fn areas_keep_recorded_sizes_and_measure_missing_roots_without_recording_them() {
        let fixture = TempDir::new("app-area-sizes").unwrap();
        let mount = fixture.folder("mount").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "01234567-89AB-CDEF-0123-456789ABCDEF",
            100_000,
        ));
        let clock = Arc::new(ManualClock::new(1000));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .register_volume(VolumeRegistration::new("Stash", &mount))
            .unwrap();
        let area = writer
            .area(AreaSpec::new("builder", "outputs", "Stash"))
            .unwrap();
        let recorded = area.create_root("recorded").unwrap();
        let unmeasured = area.create_root("unmeasured").unwrap();
        drop(area.hold(&recorded.id, Mode::Exclusive).unwrap());
        area.pin(&recorded.id, "selected").unwrap();
        let held = area.hold(&unmeasured.id, Mode::Shared).unwrap();
        std::fs::write(unmeasured.path.join("output"), vec![42; 8192]).unwrap();

        let reader = Barge::open_read_only_with(&state, os.clone(), clock).unwrap();
        let read = |measure| areas(&reader, measure).unwrap().remove(0);
        let first = read(false);
        let by_id =
            |view: AreaView, id: &str| view.roots.into_iter().find(|root| root.id == id).unwrap();
        assert_eq!(first.status.unmeasured_roots, 1);
        let recorded_bytes = first.status.bytes;
        let recorded_before = by_id(first, &recorded.id);
        assert!(recorded_before.pinned);
        assert!(!recorded_before.bytes_approximate);
        let missing = by_id(read(false), &unmeasured.id);
        assert!(missing.held && missing.bytes_approximate);
        assert_eq!(missing.bytes, 0);

        // A complete recorded size wins even when the tree later grows.
        std::fs::write(recorded.path.join("later"), vec![42; 8192]).unwrap();
        let measured = read(true);
        assert_eq!(measured.status.unmeasured_roots, 0);
        assert!(measured.status.bytes > recorded_bytes);
        assert_eq!(by_id(measured, &recorded.id), recorded_before);
        assert_eq!(read(false).status.unmeasured_roots, 1);
        drop(held);

        os.set_uuid(&mount, None);
        let unavailable = read(false);
        assert!(unavailable.status.unavailable.is_some());
        assert!(unavailable.roots.is_empty());
    }

    #[test]
    fn cleanup_preview_reports_both_policies_without_removing_or_recording_anything() {
        let fixture = TempDir::new("app-cleanup-preview").unwrap();
        let mount = fixture.folder("mount").unwrap();
        let absent = fixture.folder("absent").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "01234567-89AB-CDEF-0123-456789ABCDEF",
            100_000,
        ));
        os.add_volume(&absent, Some("11111111-2222-3333-4444-555555555555"), 0);
        let clock = Arc::new(ManualClock::new(1000));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .register_volume(
                VolumeRegistration::new("Stash", &mount)
                    .reserve_bytes(90_000)
                    .floor_bytes(1),
            )
            .unwrap();
        writer
            .register_volume(VolumeRegistration::new("Archive", &absent))
            .unwrap();
        let build = writer
            .area(AreaSpec::new("builder", "outputs", "Stash"))
            .unwrap()
            .create_root("build")
            .unwrap();
        std::fs::write(build.path.join("output"), vec![42; 8192]).unwrap();
        let leftover = build.path.parent().unwrap().join(".trash").join("leftover");
        std::fs::create_dir_all(&leftover).unwrap();
        let scratch = writer
            .scratch("Stash", "project")
            .unwrap()
            .create("expired", Duration::from_secs(1))
            .unwrap();
        clock.advance(2000);
        os.set_free(&mount, 0);
        os.set_uuid(&absent, None);

        let reader = Barge::open_read_only_with(&state, os, clock).unwrap();
        let result = cleanup_preview(&reader).unwrap();
        assert!(result.prune.iter().any(|pass| {
            pass.volume == "Archive" && matches!(pass.pass, PreviewPass::Skipped { .. })
        }));
        assert!(result.prune.iter().any(|pass| {
            matches!(&pass.pass, PreviewPass::Ready { report }
                if report.dry_run && report.evicted.iter().any(|entry| entry.path == build.path))
        }));
        assert!(matches!(
            housekeeping_preview(&reader, &MaintainCancel::new()),
            PreviewPass::Ready { report }
                if report.dry_run
                    && report.deleted.iter().any(|entry| entry.path == scratch.path)
                    && report.preview_trash_paths.as_slice() == std::slice::from_ref(&leftover)
        ));
        assert!(build.path.join("output").is_file());
        assert!(scratch.path.is_dir());
        assert!(leftover.is_dir());
        assert!(!state.join("maintain.json").exists());
        assert!(!state.join("maintain.lock").exists());
    }

    #[test]
    fn cleanup_preview_keeps_prune_results_when_housekeeping_config_cannot_be_read() {
        let fixture = TempDir::new("app-cleanup-config-error").unwrap();
        let mount = fixture.folder("mount").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "01234567-89AB-CDEF-0123-456789ABCDEF",
            100_000,
        ));
        let clock = Arc::new(ManualClock::new(0));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .register_volume(VolumeRegistration::new("Stash", &mount))
            .unwrap();
        let config = state.join("maintain-config.json");
        std::fs::write(&config, "{").unwrap();

        let reader = Barge::open_read_only_with(&state, os, clock).unwrap();
        let prune = cleanup_preview(&reader).unwrap();
        let response = serde_json::to_value(&prune).unwrap();
        assert_eq!(response["prune"][0]["state"], "ready");
        assert_eq!(response["prune"][0]["report"]["dry_run"], true);
        let housekeeping =
            serde_json::to_value(housekeeping_preview(&reader, &MaintainCancel::new())).unwrap();
        assert_eq!(housekeeping["state"], "failed");
        assert!(housekeeping["error"]
            .as_str()
            .unwrap()
            .contains("maintain-config.json"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "{");
        assert!(!state.join("maintain.json").exists());
    }

    #[test]
    fn cancelled_housekeeping_preview_stops_and_reports_cancelled() {
        let fixture = TempDir::new("app-housekeeping-cancel").unwrap();
        let mount = fixture.folder("mount").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "01234567-89AB-CDEF-0123-456789ABCDEF",
            100_000,
        ));
        let clock = Arc::new(ManualClock::new(1000));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .register_volume(VolumeRegistration::new("Stash", &mount))
            .unwrap();
        let scratch = writer
            .scratch("Stash", "project")
            .unwrap()
            .create("expired", Duration::from_secs(1))
            .unwrap();
        clock.advance(2000);
        let cancel = MaintainCancel::new();
        cancel.cancel();
        let reader = Barge::open_read_only_with(&state, os, clock).unwrap();
        let pass = housekeeping_preview(&reader, &cancel);
        let response = serde_json::to_value(&pass).unwrap();
        assert_eq!(response["state"], "failed");
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("maintenance was cancelled"));
        assert!(scratch.path.is_dir());
        assert!(!state.join("maintain.json").exists());
    }

    #[test]
    fn reports_present_absent_and_mismatched_identity() {
        let fixture = TempDir::new("app-volume").unwrap();
        let mount = fixture.folder("mount").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "01234567-89AB-CDEF-0123-456789ABCDEF",
            1234,
        ));
        let clock = Arc::new(ManualClock::new(0));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .register_volume(
                VolumeRegistration::new("Builds", &mount)
                    .reserve_bytes(500)
                    .floor_bytes(200),
            )
            .unwrap();
        let account = Barge::open_read_only_with(&state, os.clone(), clock).unwrap();
        let snapshot = || volumes(&account).unwrap().remove(0);
        assert_eq!(snapshot().presence, Presence::Present);
        assert_eq!(snapshot().free_bytes, Some(1234));
        assert!(!snapshot().is_ram);

        let full = overview(&account).unwrap();
        assert_eq!(full.volumes.len(), 1);
        assert_eq!(full.volumes[0].reserve_bytes, 500);
        assert_eq!(full.volumes[0].floor_bytes, 200);
        assert!(full.ram_volumes.is_empty());

        os.set_uuid(&mount, None);
        assert_eq!(snapshot().presence, Presence::Absent);
        assert_eq!(snapshot().free_bytes, None);
        os.set_uuid(&mount, Some("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));
        assert_eq!(snapshot().presence, Presence::Mismatch);
        assert_eq!(snapshot().free_bytes, None);
    }

    #[test]
    fn overview_reports_ram_volume_and_scratch_per_project() {
        let fixture = TempDir::new("app-ram-scratch").unwrap();
        let disk_mount = fixture.folder("stash").unwrap();
        let ram_mount = fixture.folder("ram").unwrap();
        let state = fixture.child("state");
        let os = Arc::new(FakeOs::with_volume(
            &disk_mount,
            "01234567-89AB-CDEF-0123-456789ABCDEF",
            100 * 1024 * 1024 * 1024,
        ));
        os.add_volume(
            &ram_mount,
            Some("11111111-2222-3333-4444-555555555555"),
            6 * 1024 * 1024 * 1024,
        );
        let clock = Arc::new(ManualClock::new(1_000_000));
        let writer = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();
        writer
            .register_volume(VolumeRegistration::new("Stash", &disk_mount))
            .unwrap();
        writer
            .register_ram_volume(RamRegistration {
                name: "RAM".into(),
                size_bytes: 8 * 1024 * 1024 * 1024,
                mount: Some(ram_mount.clone()),
                reserve_bytes: Some(2 * 1024 * 1024 * 1024),
            })
            .unwrap();
        let scratch = writer.scratch("Stash", "effigy").unwrap();
        scratch
            .create("test-run", Duration::from_secs(3600))
            .unwrap();

        let reader = Barge::open_read_only_with(&state, os, clock).unwrap();
        let full = overview(&reader).unwrap();
        assert_eq!(full.volumes.len(), 1);
        assert_eq!(full.volumes[0].name, "Stash");
        assert_eq!(full.ram_volumes.len(), 1);
        assert_eq!(full.ram_volumes[0].name, "RAM");
        assert_eq!(full.ram_volumes[0].size_bytes, 8 * 1024 * 1024 * 1024);
        assert_eq!(full.ram_volumes[0].presence, Presence::Absent);
        let projects = areas(&reader, false).unwrap();
        assert_eq!(projects.len(), 1);
        assert!(projects[0].scratch);
        assert_eq!(projects[0].status.name, "effigy");
        assert_eq!(projects[0].status.volume, "Stash");
        assert_eq!(projects[0].roots.len(), 1);
        assert_eq!(projects[0].roots[0].expires_unix_ms, Some(4_600_000));
        assert!(full.housekeeping.last_run.is_none());
        assert!(full.housekeeping.error.is_none());

        writer.maintain(barge::MaintainOptions::new()).unwrap();
        let after = overview(&reader).unwrap();
        assert!(after.housekeeping.last_run.is_some());
        assert!(after.housekeeping.error.is_none());

        std::fs::write(state.join("maintain.json"), "not valid json").unwrap();
        let corrupt = overview(&reader).unwrap();
        assert!(corrupt.housekeeping.last_run.is_none());
        assert!(corrupt.housekeeping.error.is_some());
    }
}
