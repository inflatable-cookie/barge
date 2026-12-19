#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::{self, FileTimes};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use barge::testing::TempDir;
use barge::{
    Absent, AreaSpec, Barge, Class, Clock, ErrorKind, FakeOs, MaintainCancel, MaintainConfig,
    MaintainOptions, ManualClock, Mode, Os, Placement, RamRegistration, StragglerAction,
    StragglerDisposition, StragglerInspection, StragglerMode, VolumeRegistration,
};

const GIB: u64 = 1 << 30;
const DISK_UUID_A: &str = "11111111-2222-3333-4444-555555555555";
const DISK_UUID_B: &str = "22222222-3333-4444-5555-666666666666";

#[derive(Debug)]
struct RamCapableOs {
    inner: FakeOs,
    ram_mount: PathBuf,
    ram_present: AtomicBool,
}

impl RamCapableOs {
    fn new(inner: FakeOs, ram_mount: PathBuf, ram_present: bool) -> Self {
        Self {
            inner,
            ram_mount,
            ram_present: AtomicBool::new(ram_present),
        }
    }
}

impl Os for RamCapableOs {
    fn volume_identity(&self, mount: &Path) -> barge::Result<Option<String>> {
        self.inner.volume_identity(mount)
    }

    fn free_bytes(&self, path: &Path) -> barge::Result<u64> {
        self.inner.free_bytes(path)
    }

    fn is_ram_mount(&self, mount: &Path) -> barge::Result<bool> {
        Ok(mount == self.ram_mount && self.ram_present.load(Ordering::SeqCst))
    }
}

#[derive(Debug)]
struct SteppingClock {
    unix_ms: AtomicU64,
    origin: Instant,
    step_ms: u64,
    calls: AtomicU64,
}

impl SteppingClock {
    fn new(unix_ms: u64, step_ms: u64) -> Self {
        Self {
            unix_ms: AtomicU64::new(unix_ms),
            origin: Instant::now(),
            step_ms,
            calls: AtomicU64::new(0),
        }
    }
}

impl Clock for SteppingClock {
    fn now_unix_ms(&self) -> u64 {
        self.unix_ms.load(Ordering::SeqCst)
    }

    fn now_monotonic(&self) -> Instant {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.origin + Duration::from_millis(n * self.step_ms)
    }
}

#[derive(Debug)]
struct ControlledMonotonicClock {
    unix_ms: AtomicU64,
    origin: Instant,
    elapsed_ms: AtomicU64,
}

impl ControlledMonotonicClock {
    fn new(unix_ms: u64) -> Self {
        Self {
            unix_ms: AtomicU64::new(unix_ms),
            origin: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
        }
    }

    fn advance_monotonic(&self, by: Duration) {
        let by_ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.elapsed_ms.fetch_add(by_ms, Ordering::SeqCst);
    }
}

impl Clock for ControlledMonotonicClock {
    fn now_unix_ms(&self) -> u64 {
        self.unix_ms.load(Ordering::SeqCst)
    }

    fn now_monotonic(&self) -> Instant {
        self.origin + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
    }

    fn uses_realtime_monotonic(&self) -> bool {
        false
    }
}

#[test]
fn maintain_sweeps_expired_scratch_reaps_trash_respects_holds_and_pins_and_is_idempotent() {
    let temp = TempDir::new("maintain-core").unwrap();
    let mount = temp.folder("stash").unwrap();
    let ram_mount = temp.folder("ram").unwrap();
    let state = temp.folder("state").unwrap();

    let fake_os = FakeOs::with_volume(&mount, DISK_UUID_A, 50 * GIB);
    fake_os.add_volume(&ram_mount, None, GIB);
    let os = Arc::new(RamCapableOs::new(fake_os, ram_mount.clone(), true));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let barge = Barge::open_with(&state, os.clone(), clock.clone()).unwrap();

    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();
    barge
        .register_ram_volume(RamRegistration {
            name: "RAM".into(),
            size_bytes: GIB,
            mount: Some(ram_mount.clone()),
            reserve_bytes: Some(256 * 1024 * 1024),
        })
        .unwrap();
    barge
        .set_layout(
            Class::Scratch,
            Placement {
                volume: "Stash".into(),
                path: "scratch".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();

    let scratch = barge.scratch("Stash", "effigy").unwrap();
    let expired_idle = scratch.create("idle", Duration::from_secs(60)).unwrap();
    fs::write(expired_idle.path.join("junk.bin"), vec![b'x'; 8192]).unwrap();
    let expired_held = scratch.create("held", Duration::from_secs(60)).unwrap();
    let _hold = scratch
        .area()
        .hold(&expired_held.id, Mode::Exclusive)
        .unwrap();
    let expired_pinned = scratch.create("pinned", Duration::from_secs(60)).unwrap();
    scratch
        .area()
        .pin(&expired_pinned.id, "keep for diagnosis")
        .unwrap();
    let fresh = scratch.create("fresh", Duration::from_secs(600)).unwrap();

    let ram_scratch = barge.scratch("RAM", "effigy").unwrap();
    let ram_expired = ram_scratch
        .create("ram-old", Duration::from_secs(60))
        .unwrap();
    fs::write(ram_expired.path.join("ram.bin"), vec![b'r'; 4096]).unwrap();
    let ram_fresh = ram_scratch
        .create("ram-fresh", Duration::from_secs(600))
        .unwrap();

    // Leftover trash in a non-scratch consumer area: an interrupted deletion
    // with marker still present, plus an empty unmarked directory residue, and
    // a foreign non-empty unmarked folder that must be preserved.
    let area = barge.area(AreaSpec::new("oxide", "pool", "Stash")).unwrap();
    let to_trash = area.create_root("old-slot").unwrap();
    fs::write(to_trash.path.join("build.bin"), vec![b'o'; 8192]).unwrap();
    let trash_dir = to_trash.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash_dir).unwrap();
    let leftover_owned = trash_dir.join(&to_trash.folder);
    fs::rename(&to_trash.path, &leftover_owned).unwrap();
    let leftover_empty = trash_dir.join("slot-empty-residue");
    fs::create_dir(&leftover_empty).unwrap();
    let foreign_trash = trash_dir.join("foreign-nonempty");
    fs::create_dir(&foreign_trash).unwrap();
    fs::write(foreign_trash.join("keep.txt"), b"foreign").unwrap();

    // Advance past the 60s TTL; 600s roots remain unexpired.
    clock.advance(120_000);

    // Dry-run previews without deleting or creating maintain.json.
    let preview = barge
        .maintain(MaintainOptions::new().dry_run(true))
        .unwrap();
    assert!(preview.dry_run);
    assert!(preview.complete);
    assert_eq!(preview.reclaimed_entries, 4);
    assert!(preview.reclaimed_bytes > 0);
    assert_eq!(preview.kept_entries, 3); // held, pinned, foreign_trash
    assert_eq!(preview.preview_trash_paths.len(), 2);
    assert!(preview.preview_trash_paths.contains(&leftover_owned));
    assert!(preview.preview_trash_paths.contains(&leftover_empty));
    assert!(expired_idle.path.exists());
    assert!(ram_expired.path.exists());
    assert!(leftover_owned.exists());
    assert!(leftover_empty.exists());
    assert!(barge.last_maintain().unwrap().is_none());

    // Live pass reclaims expired idle disk + RAM scratch and owned/empty trash.
    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(!report.dry_run);
    assert!(report.complete);
    assert!(!report.resumed);
    let json = serde_json::to_value(&report).unwrap();
    assert!(json.get("preview_trash_paths").is_none());
    assert_eq!(report.reclaimed_entries, 4);
    assert_eq!(report.kept_entries, 3);
    assert!(!expired_idle.path.exists());
    assert!(!ram_expired.path.exists());
    assert!(!leftover_owned.exists());
    assert!(!leftover_empty.exists());

    // Protected and foreign entries remain untouched.
    assert!(expired_held.path.exists());
    assert!(expired_pinned.path.exists());
    assert!(fresh.path.exists());
    assert!(ram_fresh.path.exists());
    assert!(foreign_trash.join("keep.txt").exists());

    let recorded = barge.last_maintain().unwrap().unwrap();
    assert_eq!(recorded.reclaimed_bytes, report.reclaimed_bytes);
    assert_eq!(recorded.reclaimed_entries, 4);
    assert!(recorded.complete);
    assert!(recorded.error.is_none());

    // Shared registry files are untouched; maintain.json is separate.
    assert!(state.join("maintain.json").is_file());

    // Second pass is idempotent: reclaims 0 entries and keeps protected/foreign entries.
    clock.advance(1_000);
    let second = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(second.complete);
    assert!(!second.resumed);
    assert_eq!(second.reclaimed_bytes, 0);
    assert_eq!(second.reclaimed_entries, 0);
    assert!(expired_held.path.exists());
    assert!(expired_pinned.path.exists());
    assert!(foreign_trash.join("keep.txt").exists());
}

#[test]
fn maintain_skips_absent_ram_volume_without_failing() {
    let temp = TempDir::new("maintain-absent-ram").unwrap();
    let ram_mount = temp.folder("ram").unwrap();
    let state = temp.folder("state").unwrap();

    let fake_os = FakeOs::new();
    fake_os.add_volume(&ram_mount, None, GIB);
    let os = Arc::new(RamCapableOs::new(fake_os, ram_mount.clone(), false));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock).unwrap();

    barge
        .register_ram_volume(RamRegistration {
            name: "RAM".into(),
            size_bytes: GIB,
            mount: Some(ram_mount),
            reserve_bytes: Some(256 * 1024 * 1024),
        })
        .unwrap();

    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(report.complete);
    assert_eq!(report.reclaimed_entries, 0);
}

#[test]
fn maintain_pauses_at_time_bound_and_resumes_next_run() {
    let temp = TempDir::new("maintain-resume").unwrap();
    let mount_a = temp.folder("alpha").unwrap();
    let mount_b = temp.folder("beta").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount_a, DISK_UUID_A, 20 * GIB));
    os.add_volume(&mount_b, Some(DISK_UUID_B), 20 * GIB);
    // Start at t=1_000_000ms; each now_monotonic() call advances by 1_000ms.
    let clock = Arc::new(SteppingClock::new(1_000_000, 1_000));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();

    barge
        .register_volume(VolumeRegistration::new("Alpha", &mount_a))
        .unwrap();
    barge
        .register_volume(VolumeRegistration::new("Beta", &mount_b))
        .unwrap();

    // Create 1 held root + 2 expired roots on Alpha, and 2 expired roots on Beta,
    // spaced in creation time so listing order is deterministic regardless of random IDs.
    let scratch_a = barge.scratch("Alpha", "proj-a").unwrap();
    let held_a = scratch_a.create("held", Duration::from_secs(60)).unwrap();
    let _hold = scratch_a.area().hold(&held_a.id, Mode::Exclusive).unwrap();
    clock.unix_ms.store(1_000_010, Ordering::SeqCst);
    let exp_a1 = scratch_a.create("a1", Duration::from_secs(60)).unwrap();
    clock.unix_ms.store(1_000_020, Ordering::SeqCst);
    let exp_a2 = scratch_a.create("a2", Duration::from_secs(60)).unwrap();

    let scratch_b = barge.scratch("Beta", "proj-b").unwrap();
    clock.unix_ms.store(1_000_030, Ordering::SeqCst);
    let exp_b1 = scratch_b.create("b1", Duration::from_secs(60)).unwrap();
    clock.unix_ms.store(1_000_040, Ordering::SeqCst);
    let exp_b2 = scratch_b.create("b2", Duration::from_secs(60)).unwrap();

    clock.unix_ms.store(2_000_000, Ordering::SeqCst);

    // Budget = 1000ms -> 1 item per run before pausing at the start of the next item.
    // Run 1: inspects held_a (did_work=true, clock advances -> expired before exp_a1).
    let opts = MaintainOptions::new().budget(Duration::from_millis(1000));
    let run1 = barge.maintain(opts).unwrap();
    assert!(!run1.complete);
    assert!(
        run1.entry_error.is_none(),
        "a real deadline pause carries no per-entry failure: {run1:?}"
    );
    assert!(!run1.resumed);
    assert_eq!(run1.kept_entries, 1);
    assert_eq!(run1.reclaimed_entries, 0);
    assert!(exp_a1.path.exists());

    // Run 2: resumes past held_a, deletes exp_a1, pauses before exp_a2!
    let run2 = barge.maintain(opts).unwrap();
    assert!(!run2.complete);
    assert!(run2.resumed);
    assert_eq!(run2.kept_entries, 0, "must skip already-inspected held_a");
    assert_eq!(run2.reclaimed_entries, 1);
    assert!(!exp_a1.path.exists());
    assert!(exp_a2.path.exists());

    // Run 3: deletes exp_a2, pauses before Beta/exp_b1.
    let run3 = barge.maintain(opts).unwrap();
    assert!(!run3.complete);
    assert!(run3.resumed);
    assert_eq!(run3.reclaimed_entries, 1);
    assert!(!exp_a2.path.exists());
    assert!(exp_b1.path.exists());

    // Run 4 & 5: finishes Beta with a generous budget -> complete = true and clears cursor.
    let run4 = barge
        .maintain(MaintainOptions::new().budget(Duration::from_secs(60)))
        .unwrap();
    assert!(run4.complete);
    assert!(run4.resumed);
    assert_eq!(run4.reclaimed_entries, 2);
    assert!(!exp_b1.path.exists());
    assert!(!exp_b2.path.exists());

    // Subsequent run starts fresh from the beginning (`resumed: false`).
    let run5 = barge
        .maintain(MaintainOptions::new().budget(Duration::from_secs(60)))
        .unwrap();
    assert!(run5.complete);
    assert!(!run5.resumed);
    assert_eq!(run5.reclaimed_entries, 0);
    assert_eq!(run5.kept_entries, 1); // held_a inspected again on the fresh pass
}

#[test]
fn maintain_stops_when_cancelled_and_does_not_report_a_deadline_pause() {
    let temp = TempDir::new("maintain-cancel").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();
    let scratch = barge.scratch("Stash", "project").unwrap();
    let expired = scratch.create("old", Duration::from_secs(1)).unwrap();
    clock.advance(2000);

    let cancel = MaintainCancel::new();
    let trigger = cancel.clone();
    barge::testing::set_maintain_probe(Some(Box::new(move || trigger.cancel())));
    let error = barge
        .maintain_with_cancel(MaintainOptions::new(), &cancel)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Refused);
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(expired.path.is_dir(), "cancelled pass must not delete work");
    let recorded = barge.last_maintain().unwrap().unwrap();
    assert!(!recorded.complete);
    assert!(recorded
        .error
        .as_deref()
        .is_some_and(|reason| reason.contains("cancelled")));
}

#[test]
fn maintain_pauses_and_resumes_mid_trash_and_rejects_out_of_range_budgets() {
    let temp = TempDir::new("maintain-trash-resume").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(SteppingClock::new(1_000_000, 100));
    let barge = Barge::open_with(&state, os, clock).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    assert_eq!(
        barge
            .maintain(MaintainOptions::new().budget(Duration::ZERO))
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );
    assert_eq!(
        barge
            .maintain(
                MaintainOptions::new().budget(barge::MAX_MAINTAIN_BUDGET + Duration::from_secs(1))
            )
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );

    let area = barge.area(AreaSpec::new("oxide", "pool", "Stash")).unwrap();
    let mut trashed = Vec::new();
    let mut trash_dir = None;
    for i in 0..3 {
        let root = area.create_root(&format!("slot-{i}")).unwrap();
        let entry_trash_dir = root.path.parent().unwrap().join(".trash");
        fs::create_dir_all(&entry_trash_dir).unwrap();
        let dst = entry_trash_dir.join(format!("entry-{i}-{}", root.folder));
        fs::rename(&root.path, &dst).unwrap();
        trashed.push(dst);
        trash_dir.get_or_insert(entry_trash_dir);
    }
    let trash_dir = trash_dir.unwrap();

    let opts = MaintainOptions::new().budget(Duration::from_millis(1000));
    let r1 = barge.maintain(opts).unwrap();
    assert!(!r1.complete);
    assert_eq!(r1.reclaimed_entries, 1);
    assert!(!trashed[0].exists());
    assert!(trashed[2].exists());
    assert!(fs::read_dir(&trash_dir).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".barge-claim-")));

    let mut report = r1;
    for _ in 0..10 {
        if report.complete {
            break;
        }
        report = barge.maintain(opts).unwrap();
    }
    assert!(report.complete, "the resumed sweep should finish the trash");
    assert!(report.resumed);
    assert!(trashed.iter().all(|path| !path.exists()));
    assert!(!fs::read_dir(&trash_dir).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".barge-claim-")));
}

#[test]
fn maintain_sweeps_first_and_resumes_a_tree_delete_at_the_deadline() {
    let temp = TempDir::new("maintain-tree-deadline").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(SteppingClock::new(1_000_000, 500));
    let barge = Barge::open_with(&state, os, clock).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    let area = barge.area(AreaSpec::new("oxide", "pool", "Stash")).unwrap();
    let root = area.create_root("large").unwrap();
    for index in 0..40 {
        fs::write(
            root.path.join(format!("file-{index:03}.bin")),
            vec![b'x'; 1024],
        )
        .unwrap();
    }
    let trash = root.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash).unwrap();
    let entry = trash.join(format!("entry-{}", root.folder));
    fs::rename(&root.path, &entry).unwrap();

    // Usage is deliberately slow too, but cannot delay the first sweep.
    for index in 0..80 {
        let folder = mount.join(format!("loose-{index:03}"));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("data.bin"), b"usage").unwrap();
    }

    // Dry runs can preview the tree, but must not create a usage cache.
    barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_secs(30))
                .dry_run(true),
        )
        .unwrap();
    assert!(entry.exists());
    assert!(barge.usage().unwrap().is_none());

    let first = barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_secs(30))
                .watchdog_grace(Duration::from_secs(3600))
                .watchdog_exit(false),
        )
        .unwrap();
    assert!(
        !first.complete,
        "the large tree should pause at the deadline"
    );
    assert_eq!(
        first.reclaimed_entries, 0,
        "the trash entry is still present"
    );
    assert!(
        first.reclaimed_bytes > 0,
        "count only bytes unlinked so far"
    );

    let run = barge.last_maintain().unwrap().unwrap();
    assert!(!run.usage_skipped);
    assert!(run.usage_duration_ms.unwrap() <= 8_000);
    let usage = barge
        .usage()
        .unwrap()
        .expect("usage must be saved after sweeping");
    assert!(usage.volumes[0].progress.is_some());

    let claim = fs::read_dir(&trash)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".barge-claim-")
        })
        .expect("a paused deletion remains in trash under its claim name");
    assert!(claim.exists());

    let second = barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_secs(120))
                .watchdog_grace(Duration::from_secs(3600))
                .watchdog_exit(false),
        )
        .unwrap();
    assert!(second.complete);
    assert!(second.resumed);
    assert!(!claim.exists(), "the next pass finishes the same tree");
}

#[test]
fn maintain_walks_undeletable_trash_entry_once_and_reclaims_following_entries() {
    let temp = TempDir::new("maintain-stuck-trash").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    // Each monotonic check advances 100ms against a 60s budget: looping on an
    // undeletable entry would burn the whole budget on repeats before moving on.
    let clock = Arc::new(SteppingClock::new(1_000_000, 100));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    let first_area = barge.area(AreaSpec::new("ns", "alpha", "Stash")).unwrap();
    let deep_root = first_area.create_root("deep").unwrap();
    let mut nested = deep_root.path.clone();
    for _ in 0..132 {
        nested = nested.join("d");
        fs::create_dir(&nested).unwrap();
    }
    fs::write(nested.join("leaf.bin"), vec![1_u8; 64]).unwrap();

    let trash_dir = deep_root.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash_dir).unwrap();
    let deep_trash = trash_dir.join(format!("00-deep-{}", deep_root.folder));
    fs::rename(&deep_root.path, &deep_trash).unwrap();

    let clean_root = first_area.create_root("clean").unwrap();
    fs::write(clean_root.path.join("payload.bin"), vec![2_u8; 1024]).unwrap();
    let clean_trash = trash_dir.join(format!("01-clean-{}", clean_root.folder));
    fs::rename(&clean_root.path, &clean_trash).unwrap();

    // A later area with expired scratch must still run in the same pass.
    let later_scratch = barge.scratch("Stash", "zeta").unwrap();
    let expired = later_scratch
        .create("old", Duration::from_secs(60))
        .unwrap();
    fs::write(expired.path.join("old.bin"), vec![3_u8; 512]).unwrap();
    clock.unix_ms.store(2_000_000, Ordering::SeqCst);

    let opts = MaintainOptions::new().budget(Duration::from_secs(60));
    let run1 = barge.maintain(opts).unwrap();
    assert!(
        run1.complete,
        "stuck entry must not burn budget or prevent completion"
    );
    assert_eq!(run1.kept_entries, 1, "kept entries: {:?}", run1.kept);
    assert_eq!(run1.reclaimed_entries, 2);
    assert!(!clean_trash.exists());
    assert!(!expired.path.exists());
    let claim_kept_path = run1.kept[0].path.clone();
    assert!(claim_kept_path.exists());

    // A fresh pass visits that stuck claim once too, without inflating kept count.
    let run2 = barge.maintain(opts).unwrap();
    assert!(run2.complete);
    assert_eq!(run2.kept_entries, 1);
    assert_eq!(run2.reclaimed_entries, 0);
    assert_eq!(run2.kept[0].path, claim_kept_path);
}

#[test]
fn maintain_isolates_area_errors_without_starving_later_areas() {
    let temp = TempDir::new("maintain-error-isolation").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    // First area in sorted order fails when `.trash` is a regular file instead of a directory.
    let failing = barge.area(AreaSpec::new("ns", "alpha", "Stash")).unwrap();
    let seed = failing.create_root("seed").unwrap();
    let failing_base = seed.path.parent().unwrap().to_path_buf();
    let bad_trash = failing_base.join(".trash");
    let _ = fs::remove_dir_all(&bad_trash);
    fs::write(&bad_trash, b"not-a-dir").unwrap();

    // Second area still has valid expired scratch that must be reclaimed.
    let healthy = barge.scratch("Stash", "beta").unwrap();
    let expired = healthy.create("old", Duration::from_secs(60)).unwrap();
    fs::write(expired.path.join("data.bin"), vec![4_u8; 1024]).unwrap();
    clock.set(2_000_000);

    let err = barge.maintain(MaintainOptions::new()).unwrap_err();
    assert!(!err.to_string().is_empty());
    assert!(
        !expired.path.exists(),
        "later area should still be maintained despite earlier area error"
    );

    let recorded = barge.last_maintain().unwrap().unwrap();
    assert!(!recorded.complete);
    assert!(recorded.error.is_some());
    assert_eq!(recorded.reclaimed_entries, 1);
}

fn set_mtime(path: &Path, unix_ms: u64) {
    let ts = UNIX_EPOCH + Duration::from_millis(unix_ms);
    let file = fs::File::open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(ts)).unwrap();
}

fn setup_straggler_fixture(
    name: &str,
    now_ms: u64,
) -> (TempDir, PathBuf, PathBuf, Arc<ManualClock>, Barge) {
    let temp = TempDir::new(name).unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 50 * GIB));
    let clock = Arc::new(ManualClock::new(now_ms));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();
    barge
        .set_layout(
            Class::Scratch,
            Placement {
                volume: "Stash".into(),
                path: "scratch".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
    fs::create_dir_all(mount.join("scratch")).unwrap();
    (temp, mount, state, clock, barge)
}

#[test]
fn maintain_deletes_read_only_straggler_tree_without_touching_symlink_target() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let now = 10_000_000_000;
    let (_temp, mount, _state, _clock, barge) = setup_straggler_fixture("maintain-read-only", now);
    let dir = mount.join("scratch/old");
    let nested = dir.join("nested");
    let target = mount.join("outside");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(nested.join("data"), b"data").unwrap();
    symlink(&target, dir.join("link")).unwrap();
    for path in [&nested, &dir] {
        set_mtime(path, 1_000);
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    set_mtime(&nested.join("data"), 1_000);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();
    barge
        .set_maintain_config(&MaintainConfig {
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 1,
            ..Default::default()
        })
        .unwrap();
    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(report.complete, "{report:?}");
    assert!(!dir.exists());
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o555);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn maintain_straggler_sweep_respects_grace_symlinks_holds_bounds_and_report_vs_delete() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let two_days_ms = 2 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-stragglers", now_ms);

    // Default config is report-only, 7-day grace, empty exclude.
    let defaults = barge.maintain_config().unwrap();
    assert_eq!(defaults.budget_s, None);
    assert_eq!(defaults.straggler_mode, StragglerMode::Report);
    assert_eq!(defaults.straggler_grace_s, 7 * 24 * 60 * 60);
    assert!(defaults.straggler_exclude.is_empty());

    // Declared scratch area with:
    // - an unexpired Barge root (must stay)
    // - an old straggler dir (8 days old -> candidate)
    // - an old straggler dir whose nested child is fresh (2 days old -> within grace)
    // - a top-level symlink (ignored)
    // - an old straggler dir containing a symlink to an external fresh folder (symlink ignored)
    // - a held straggler dir (flock held -> kept)
    let scratch = barge.scratch("Stash", "barge").unwrap();
    let owned_root = scratch.create("owned", Duration::from_secs(3600)).unwrap();
    let area_dir = mount.join("scratch/barge");

    let old_dir = area_dir.join("loose-old");
    fs::create_dir(&old_dir).unwrap();
    let old_file = old_dir.join("dump.bin");
    fs::write(&old_file, vec![b'a'; 4096]).unwrap();
    set_mtime(&old_file, now_ms - eight_days_ms);
    set_mtime(&old_dir, now_ms - eight_days_ms);

    let active_tree = area_dir.join("loose-active");
    fs::create_dir(&active_tree).unwrap();
    let active_child = active_tree.join("fresh.log");
    fs::write(&active_child, b"recent").unwrap();
    set_mtime(&active_child, now_ms - two_days_ms);
    set_mtime(&active_tree, now_ms - eight_days_ms);

    let outside = mount.join("outside-target");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("important.txt"), b"keep").unwrap();
    let top_link = area_dir.join("top-link");
    symlink(&outside, &top_link).unwrap();

    let with_inner_link = area_dir.join("with-inner-link");
    fs::create_dir(&with_inner_link).unwrap();
    let inner_file = with_inner_link.join("old.txt");
    fs::write(&inner_file, vec![b'b'; 2048]).unwrap();
    symlink(&outside, with_inner_link.join("escape-link")).unwrap();
    set_mtime(&inner_file, now_ms - eight_days_ms);
    set_mtime(&with_inner_link, now_ms - eight_days_ms);

    let held_dir = area_dir.join("held-straggler");
    fs::create_dir(&held_dir).unwrap();
    let held_file = held_dir.join("in-use.bin");
    fs::write(&held_file, vec![b'c'; 1024]).unwrap();
    set_mtime(&held_file, now_ms - eight_days_ms);
    set_mtime(&held_dir, now_ms - eight_days_ms);
    let _hold_guard = barge::testing::hold_path_exclusive(&held_dir).unwrap();

    // Non-scratch area unmarked folder must never be touched or reported as scratch straggler.
    let builds_area = barge.area(AreaSpec::new("oxide", "pool", "Stash")).unwrap();
    let _builds_seed = builds_area.create_root("slot").unwrap();
    let non_scratch_unmarked = mount.join("oxide/pool/manual");
    fs::create_dir_all(&non_scratch_unmarked).unwrap();
    fs::write(non_scratch_unmarked.join("keep.bin"), b"keep").unwrap();
    set_mtime(
        &non_scratch_unmarked.join("keep.bin"),
        now_ms - eight_days_ms,
    );
    set_mtime(&non_scratch_unmarked, now_ms - eight_days_ms);

    // 1. Report mode (default): candidates reported, nothing deleted, status records count & bytes.
    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert_eq!(report.straggler_mode, StragglerMode::Report);
    assert_eq!(report.reclaimed_entries, 0);
    assert_eq!(report.stragglers.len(), 2, "{:?}", report.stragglers);
    assert!(report
        .stragglers
        .iter()
        .all(|s| s.action == StragglerAction::Reported));
    assert!(report.stragglers.iter().any(|s| s.path == old_dir));
    assert!(report.stragglers.iter().any(|s| s.path == with_inner_link));
    assert!(!report.stragglers.iter().any(|s| s.path == active_tree));
    assert!(old_dir.exists());
    assert!(with_inner_link.exists());
    assert!(top_link.is_symlink());
    assert!(outside.join("important.txt").exists());
    assert!(report
        .kept
        .iter()
        .any(|k| k.path == top_link && k.reason.contains("symbolic link")));
    assert!(report
        .kept
        .iter()
        .any(|k| k.path == held_dir && k.reason == "held"));

    let last = barge.last_maintain().unwrap().unwrap();
    assert_eq!(last.straggler_mode, Some(StragglerMode::Report));
    assert_eq!(last.straggler_count, Some(2));
    assert!(last.straggler_bytes.unwrap() > 0);

    // 2. A bounded sample can decide an old, oversized straggler without a full walk.
    let bounded_report = barge
        .maintain_with_straggler_limit(MaintainOptions::new(), 1)
        .unwrap();
    assert!(bounded_report.stragglers.iter().any(|candidate| {
        candidate.path == with_inner_link
            && candidate.inspection == StragglerInspection::Sample
            && candidate.bytes_approximate
    }));
    let bounded_last = barge.last_maintain().unwrap().unwrap();
    assert_eq!(bounded_last.straggler_count, Some(2));
    assert!(bounded_last.straggler_bytes_approximate);

    // 3. Grace = 0 disables straggler sweep completely.
    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 0,
            straggler_exclude: vec![],
        })
        .unwrap();
    let off_report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(off_report.stragglers.is_empty());
    assert!(old_dir.exists());

    // 4. Delete mode + dry-run lists `WouldDelete` without removing files.
    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec![],
        })
        .unwrap();
    let dry_delete = barge
        .maintain(MaintainOptions::new().dry_run(true))
        .unwrap();
    assert_eq!(dry_delete.straggler_mode, StragglerMode::Delete);
    assert_eq!(dry_delete.stragglers.len(), 2);
    assert!(dry_delete
        .stragglers
        .iter()
        .all(|s| s.action == StragglerAction::WouldDelete));
    assert!(old_dir.exists());

    // 5. Live delete mode removes old_dir and with_inner_link through area trash,
    // preserves owned root, active_tree, held_dir, symlinks, outside target, and non-scratch.
    let live_delete = barge.maintain(MaintainOptions::new()).unwrap();
    assert_eq!(live_delete.stragglers.len(), 2);
    assert!(live_delete
        .stragglers
        .iter()
        .all(|s| s.action == StragglerAction::Deleted));
    assert_eq!(live_delete.reclaimed_entries, 2);
    assert!(live_delete.reclaimed_bytes > 0);
    assert!(!old_dir.exists());
    assert!(!with_inner_link.exists());
    assert!(owned_root.path.exists());
    assert!(active_tree.exists());
    assert!(held_dir.exists());
    assert!(top_link.is_symlink());
    assert!(outside.join("important.txt").exists());
    assert!(non_scratch_unmarked.join("keep.bin").exists());

    let after_last = barge.last_maintain().unwrap().unwrap();
    assert_eq!(after_last.straggler_mode, Some(StragglerMode::Delete));
    assert!(!after_last.straggler_scan_incomplete);
    assert_eq!(after_last.straggler_count, Some(0));
    assert_eq!(after_last.straggler_bytes, Some(0));
}

#[test]
fn maintain_config_accepts_a_budget_and_rejects_out_of_range_values() {
    let (_temp, _mount, state, _clock, barge) =
        setup_straggler_fixture("maintain-config-budget", 10_000_000_000);
    let config_path = state.join("maintain-config.json");

    fs::write(
        &config_path,
        r#"{"straggler_mode":"report","straggler_grace_s":60,"straggler_exclude":[]}"#,
    )
    .unwrap();
    assert_eq!(barge.maintain_config().unwrap().budget_s, None);

    fs::write(&config_path, r#"{"budget_s":1800}"#).unwrap();
    assert_eq!(barge.maintain_config().unwrap().budget_s, Some(1800));

    for budget_s in [0, barge::MAX_MAINTAIN_BUDGET.as_secs() + 1] {
        fs::write(&config_path, format!(r#"{{"budget_s":{budget_s}}}"#)).unwrap();
        let error = barge.maintain_config().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownState);
        assert!(error.to_string().contains("budget_s"), "{error}");
        assert!(error.to_string().contains("50 minutes"), "{error}");
    }
}

#[test]
fn maintain_samples_large_stragglers_and_records_pending_walks() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let two_days_ms = 2 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-straggler-samples", now_ms);
    let scratch = mount.join("scratch");

    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec![],
        })
        .unwrap();

    let idle = scratch.join("large-idle");
    let idle_nested = idle.join("nested");
    fs::create_dir_all(&idle_nested).unwrap();
    for index in 0..4 {
        let file = idle_nested.join(format!("old-{index}.bin"));
        fs::write(&file, vec![b'x'; 1024]).unwrap();
        set_mtime(&file, now_ms - eight_days_ms);
    }
    set_mtime(&idle_nested, now_ms - eight_days_ms);
    set_mtime(&idle, now_ms - eight_days_ms);

    let active = scratch.join("large-active");
    let active_nested = active.join("z-nested");
    fs::create_dir_all(&active_nested).unwrap();
    let recent_top = active.join("a-recent.log");
    fs::write(&recent_top, b"recent").unwrap();
    set_mtime(&recent_top, now_ms - two_days_ms);
    let old_top = active.join("b-old.log");
    fs::write(&old_top, b"old").unwrap();
    set_mtime(&old_top, now_ms - eight_days_ms);
    let old_nested = active_nested.join("old.bin");
    fs::write(&old_nested, vec![b'o'; 1024]).unwrap();
    set_mtime(&old_nested, now_ms - eight_days_ms);
    set_mtime(&active_nested, now_ms - eight_days_ms);
    set_mtime(&active, now_ms - eight_days_ms);

    let deep = scratch.join("deep-recent");
    let deep_nested = deep.join("nested");
    fs::create_dir_all(&deep_nested).unwrap();
    for name in ["a-old.log", "b-old.log", "c-old.log"] {
        let file = deep.join(name);
        fs::write(&file, b"old").unwrap();
        set_mtime(&file, now_ms - eight_days_ms);
    }
    let recent_deep = deep_nested.join("recent.log");
    fs::write(&recent_deep, b"recent but outside the sample").unwrap();
    set_mtime(&recent_deep, now_ms - two_days_ms);
    set_mtime(&deep_nested, now_ms - eight_days_ms);
    set_mtime(&deep, now_ms - eight_days_ms);

    let report = barge
        .maintain_with_straggler_limit(MaintainOptions::new(), 3)
        .unwrap();
    assert!(report.complete);
    assert!(!idle.exists(), "an oversized idle tree expires in one pass");
    assert!(active.exists(), "a recent top-level file protects the tree");
    assert!(
        !deep.exists(),
        "a recent file beyond the sample may be missed"
    );
    assert!(report.stragglers.iter().any(|candidate| {
        candidate.path == idle
            && candidate.action == StragglerAction::Deleted
            && candidate.inspection == StragglerInspection::Sample
    }));
    assert!(report.stragglers.iter().any(|candidate| {
        candidate.path == deep
            && candidate.action == StragglerAction::Deleted
            && candidate.inspection == StragglerInspection::Sample
    }));
    assert!(report.straggler_decisions.iter().any(|decision| {
        decision.path == active
            && decision.inspection == StragglerInspection::Sample
            && decision.disposition == StragglerDisposition::Fresh
    }));

    // A walk interrupted by the pass deadline remains visible as pending work.
    let temp = TempDir::new("maintain-straggler-pending").unwrap();
    let pending_mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(FakeOs::with_volume(&pending_mount, DISK_UUID_A, 50 * GIB));
    let clock = Arc::new(SteppingClock::new(now_ms, 100));
    let pending_barge = Barge::open_with(&state, os, clock).unwrap();
    pending_barge
        .register_volume(VolumeRegistration::new("Stash", &pending_mount))
        .unwrap();
    pending_barge
        .set_layout(
            Class::Scratch,
            Placement {
                volume: "Stash".into(),
                path: "scratch".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
    let pending_tree = pending_mount.join("scratch/pending");
    fs::create_dir_all(&pending_tree).unwrap();
    for index in 0..300 {
        let file = pending_tree.join(format!("old-{index:03}.bin"));
        fs::write(&file, vec![b'p'; 1024]).unwrap();
        set_mtime(&file, now_ms - eight_days_ms);
    }
    set_mtime(&pending_tree, now_ms - eight_days_ms);
    let paused = pending_barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_millis(150))
                .watchdog_grace(Duration::from_secs(3600))
                .watchdog_exit(false),
        )
        .unwrap();
    assert!(!paused.complete);
    assert!(paused.straggler_scan_incomplete);
    assert!(paused.stragglers.iter().any(|candidate| {
        candidate.path == pending_tree && candidate.action == StragglerAction::Pending
    }));
    let last = pending_barge.last_maintain().unwrap().unwrap();
    assert!(last.straggler_scan_incomplete);
    assert_eq!(last.straggler_count, Some(1));
    assert!(last.straggler_bytes.unwrap() > 0);
    assert!(last.straggler_bytes_approximate);
    assert_eq!(last.straggler_pending_count, 1);
}

#[test]
fn maintain_scan_error_marks_the_straggler_scan_incomplete() {
    use std::os::unix::fs::PermissionsExt;

    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-straggler-scan-error", now_ms);
    let scratch = mount.join("scratch");

    // An unreadable loose dir aborts its scan segment with an error. The pass
    // records the error and keeps going, so the scan never finishes.
    let locked = scratch.join("aaa-locked");
    fs::create_dir(&locked).unwrap();
    set_mtime(&locked, now_ms - eight_days_ms);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let error = barge.maintain(MaintainOptions::new()).unwrap_err();
    assert!(
        error.to_string().contains("aaa-locked"),
        "unexpected scan error: {error}"
    );

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

    let last = barge.last_maintain().unwrap().unwrap();
    assert!(!last.complete);
    assert!(last.error.is_some());
    assert!(
        last.straggler_scan_incomplete,
        "a scan-segment error must mark the scan incomplete: {last:?}"
    );
}

#[test]
fn maintain_straggler_exclusions_protect_claimed_subfolders_in_delete_mode() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, state, _clock, barge) =
        setup_straggler_fixture("maintain-straggler-exclude", now_ms);

    // Nucleus owns scratch/nucleus/r (undeclared area), plus an old loose dir in scratch/nucleus,
    // plus an old top-level loose folder directly under scratch/.
    let nucleus_r = mount.join("scratch/nucleus/r/run-1");
    fs::create_dir_all(&nucleus_r).unwrap();
    let nucleus_r_file = nucleus_r.join("evidence.log");
    fs::write(&nucleus_r_file, b"keep-me").unwrap();
    set_mtime(&nucleus_r_file, now_ms - eight_days_ms);
    set_mtime(&nucleus_r, now_ms - eight_days_ms);
    set_mtime(&mount.join("scratch/nucleus/r"), now_ms - eight_days_ms);

    let nucleus_junk = mount.join("scratch/nucleus/orphan-dir");
    fs::create_dir_all(&nucleus_junk).unwrap();
    let junk_file = nucleus_junk.join("junk.bin");
    fs::write(&junk_file, vec![b'x'; 2048]).unwrap();
    set_mtime(&junk_file, now_ms - eight_days_ms);
    set_mtime(&nucleus_junk, now_ms - eight_days_ms);

    let top_loose = mount.join("scratch/praxis-tmp-123");
    fs::create_dir_all(&top_loose).unwrap();
    let top_file = top_loose.join("tmp.bin");
    fs::write(&top_file, vec![b'y'; 1024]).unwrap();
    set_mtime(&top_file, now_ms - eight_days_ms);
    set_mtime(&top_loose, now_ms - eight_days_ms);

    // Also a declared scratch area with a claimed subfolder `effigy/keep`.
    let effigy_scratch = barge.scratch("Stash", "effigy").unwrap();
    let _effigy_root = effigy_scratch
        .create("run", Duration::from_secs(3600))
        .unwrap();
    let effigy_keep = mount.join("scratch/effigy/keep");
    fs::create_dir_all(&effigy_keep).unwrap();
    let effigy_keep_file = effigy_keep.join("saved.txt");
    fs::write(&effigy_keep_file, b"claimed").unwrap();
    set_mtime(&effigy_keep_file, now_ms - eight_days_ms);
    set_mtime(&effigy_keep, now_ms - eight_days_ms);

    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec!["nucleus/r".into(), "effigy/keep".into()],
        })
        .unwrap();

    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert_eq!(report.excluded.len(), 2, "{:?}", report.excluded);
    assert!(report
        .excluded
        .iter()
        .any(|e| e.path == mount.join("scratch/nucleus/r") && e.rule == "nucleus/r"));
    assert!(report
        .excluded
        .iter()
        .any(|e| e.path == effigy_keep && e.rule == "effigy/keep"));
    assert_eq!(report.stragglers.len(), 2, "{:?}", report.stragglers);
    assert!(!nucleus_junk.exists());
    assert!(!top_loose.exists());
    assert!(nucleus_r_file.exists(), "nucleus/r must never be swept");
    assert!(effigy_keep_file.exists(), "effigy/keep must never be swept");

    let last = barge.last_maintain().unwrap().unwrap();
    assert_eq!(last.stragglers_excluded, Some(2));

    // Unknown config fields are refused so typos never silently drop exclusions.
    fs::write(
        state.join("maintain-config.json"),
        r#"{"straggler_excludes": ["nucleus/r"]}"#,
    )
    .unwrap();
    assert_eq!(
        barge.maintain_config().unwrap_err().kind(),
        ErrorKind::UnknownState
    );
}

#[test]
fn maintain_straggler_glob_exclusions_protect_matching_paths() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-straggler-globs", now_ms);

    let kept = mount.join("scratch/nucleus/keep-123");
    let swept = mount.join("scratch/nucleus/drop-123");
    let sub_kept = mount.join("scratch/effigy/pinned");
    for dir in [&kept, &swept, &sub_kept] {
        fs::create_dir_all(dir).unwrap();
        let file = dir.join("data.bin");
        fs::write(&file, vec![b'z'; 512]).unwrap();
        set_mtime(&file, now_ms - eight_days_ms);
        set_mtime(dir, now_ms - eight_days_ms);
    }

    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec!["nucleus/keep-*".into(), "*/pinned".into()],
        })
        .unwrap();

    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(kept.exists(), "glob nucleus/keep-* should protect {kept:?}");
    assert!(
        sub_kept.exists(),
        "glob */pinned should protect {sub_kept:?}"
    );
    assert!(!swept.exists(), "non-matching {swept:?} should be deleted");
    assert_eq!(report.excluded.len(), 2, "{:?}", report.excluded);
}

#[test]
fn maintain_watchdog_records_incomplete_run_and_releases_lock() {
    let temp = TempDir::new("maintain-watchdog").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ControlledMonotonicClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    // Trash an entry so the pass has work waiting past the stall.
    let area = barge.area(AreaSpec::new("ns", "pool", "Stash")).unwrap();
    let root = area.create_root("slot").unwrap();
    let trash_dir = root.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash_dir).unwrap();
    let trashed = trash_dir.join(format!("entry-{}", root.folder));
    fs::rename(&root.path, &trashed).unwrap();

    // Stall the pass with the maintenance lock held, advance monotonic time past
    // budget + grace once the pass is actually inside the probe, and wait for
    // the watchdog to record the incomplete run.
    let state_file = state.join("maintain.json");
    let probe_clock = clock.clone();
    barge::testing::set_maintain_probe(Some(Box::new(move || {
        probe_clock.advance_monotonic(Duration::from_millis(300));
        let started = std::time::Instant::now();
        loop {
            let body = fs::read_to_string(&state_file).unwrap_or_default();
            if body.contains("\"budget_exceeded\": true") {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "watchdog did not record an incomplete run"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    })));

    let err = barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_millis(100))
                .watchdog_grace(Duration::from_millis(200))
                .watchdog_exit(false),
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert!(err.to_string().contains("time budget"), "{err}");

    let recorded = barge.last_maintain().unwrap().unwrap();
    assert!(!recorded.complete);
    assert!(recorded.budget_exceeded);
    assert!(recorded.error.is_none());
    assert!(recorded.straggler_scan_incomplete);
    assert!(barge
        .maintain_state()
        .unwrap()
        .unwrap()
        .running_since_unix_ms
        .is_none());
    assert!(!barge.maintain_locked().unwrap());

    // The lock is free afterwards: a fresh pass runs and finishes the work.
    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(report.complete);
    assert!(!trashed.exists());
}

#[test]
fn maintain_lock_loser_leaves_active_run_state_alone() {
    let temp = TempDir::new("maintain-lock-loser").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    // Hold the first pass at its start, with maintain.lock held. The probe is
    // installed on the pass thread because probes are thread-local.
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let first = barge.clone();
    let handle = std::thread::spawn(move || {
        barge::testing::set_maintain_probe(Some(Box::new(move || {
            let _ = release_rx.recv();
        })));
        first.maintain(MaintainOptions::new())
    });

    // Wait until the active run publishes its live marker.
    let state_file = state.join("maintain.json");
    let started = std::time::Instant::now();
    loop {
        let body = fs::read_to_string(&state_file).unwrap_or_default();
        if body.contains("\"running_since_unix_ms\"") {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "active run did not publish its live marker"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    // A competing invocation loses the lock and must not touch the state file.
    let before = fs::read(&state_file).unwrap();
    let err = barge.maintain(MaintainOptions::new()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert!(err.to_string().contains("already running"), "{err}");
    assert_eq!(fs::read(&state_file).unwrap(), before);

    // Release the active run; it completes and clears its marker.
    drop(release_tx);
    let report = handle.join().unwrap().unwrap();
    assert!(report.complete);
    let after = fs::read_to_string(&state_file).unwrap();
    assert!(!after.contains("\"running_since_unix_ms\""));
    assert!(!barge.maintain_locked().unwrap());
    barge::testing::set_maintain_probe(None);
}

#[test]
fn maintain_lock_open_failure_returns_without_watchdog_action() {
    for _ in 0..100 {
        let temp = TempDir::new("maintain-lock-unopenable").unwrap();
        let mount = temp.folder("stash").unwrap();
        let state = temp.folder("state").unwrap();

        let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
        let clock = Arc::new(ManualClock::new(1_000_000));
        let barge = Barge::open_with(&state, os, clock).unwrap();
        barge
            .register_volume(VolumeRegistration::new("Stash", &mount))
            .unwrap();

        // A directory at the lock path makes opening it fail, so the run is
        // refused before any watchdog can act. The exit is disarmed so a
        // regression fails this test instead of killing the test runner.
        fs::create_dir(state.join("maintain.lock")).unwrap();
        let err = barge
            .maintain(
                MaintainOptions::new()
                    .budget(Duration::from_millis(50))
                    .watchdog_grace(Duration::from_millis(100))
                    .watchdog_exit(false),
            )
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Io, "{err}");

        // The failed lock acquisition starts no watchdog, so there is no delayed
        // action to wait out after maintain returns.
        let body = fs::read_to_string(state.join("maintain.json")).unwrap_or_default();
        assert!(
            !body.contains("\"budget_exceeded\""),
            "watchdog acted after the lock failure: {body}"
        );
        assert!(barge.last_maintain().unwrap().is_none());
    }
}

#[test]
fn maintain_watchdog_covers_finalization() {
    let temp = TempDir::new("maintain-watchdog-finalize").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ControlledMonotonicClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    let area = barge.area(AreaSpec::new("ns", "pool", "Stash")).unwrap();
    let root = area.create_root("slot").unwrap();
    let trash_dir = root.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash_dir).unwrap();
    let trashed = trash_dir.join(format!("entry-{}", root.folder));
    fs::rename(&root.path, &trashed).unwrap();

    // Stall finalization (after the pass, before the result is recorded),
    // advance monotonic time past budget + grace, and wait until the watchdog
    // fires. The pass reaps the entry first, so the rewrite must preserve an
    // incomplete run with exact totals.
    let state_file = state.join("maintain.json");
    let probe_clock = clock.clone();
    barge::testing::set_maintain_finalize_probe(Some(Box::new(move || {
        probe_clock.advance_monotonic(Duration::from_secs(6));
        let started = std::time::Instant::now();
        loop {
            let body = fs::read_to_string(&state_file).unwrap_or_default();
            if body.contains("\"budget_exceeded\": true") {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "watchdog did not fire during finalization"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    })));

    // Leave room for the trash delete and usage phase before the
    // short grace fires mid-stall during finalization.
    let err = barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_secs(5))
                .watchdog_grace(Duration::from_millis(200))
                .watchdog_exit(false),
        )
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert!(err.to_string().contains("time budget"), "{err}");

    let recorded = barge.last_maintain().unwrap().unwrap();
    assert!(!recorded.complete);
    assert!(recorded.budget_exceeded);
    assert_eq!(recorded.reclaimed_entries, 1);
    assert!(!barge.maintain_locked().unwrap());

    // The lock is free afterwards and the entry stays reaped.
    barge::testing::set_maintain_finalize_probe(None);
    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(report.complete);
    assert!(!trashed.exists());
}

#[test]
fn stalled_usage_keeps_the_completed_sweep_and_watchdog_counts() {
    let temp = TempDir::new("maintain-stalled-usage").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ControlledMonotonicClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();
    let area = barge.area(AreaSpec::new("ns", "pool", "Stash")).unwrap();
    let root = area.create_root("slot").unwrap();
    let trash = root.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash).unwrap();
    let trashed = trash.join(format!("entry-{}", root.folder));
    fs::rename(&root.path, &trashed).unwrap();

    let state_file = state.join("maintain.json");
    barge::testing::set_maintain_usage_probe(Some(Box::new(move || {
        assert!(!trashed.exists(), "sweep must finish before usage begins");
        clock.advance_monotonic(Duration::from_secs(6));
        let started = Instant::now();
        loop {
            if fs::read_to_string(&state_file)
                .unwrap_or_default()
                .contains("\"budget_exceeded\": true")
            {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "watchdog did not fire"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    })));
    let error = barge
        .maintain(
            MaintainOptions::new()
                .budget(Duration::from_secs(5))
                .watchdog_grace(Duration::from_millis(200))
                .watchdog_exit(false),
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Refused);
    let recorded = barge.last_maintain().unwrap().unwrap();
    assert!(recorded.budget_exceeded);
    assert_eq!(recorded.reclaimed_entries, 1);
    assert!(!recorded.usage_skipped);
    assert!(barge.maintain_state().unwrap().unwrap().cursor.is_none());
    assert!(!barge.maintain_locked().unwrap());
}

#[test]
fn maintain_skips_held_area_lock_and_resumes_next_pass() {
    let temp = TempDir::new("maintain-held-lock").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let barge = Barge::open_with(&state, os, clock).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    let area = barge.area(AreaSpec::new("ns", "pool", "Stash")).unwrap();
    let root = area.create_root("slot").unwrap();
    let area_dir = root.path.parent().unwrap().to_path_buf();
    let trash_dir = area_dir.join(".trash");
    fs::create_dir_all(&trash_dir).unwrap();
    let trashed = trash_dir.join(format!("entry-{}", root.folder));
    fs::rename(&root.path, &trashed).unwrap();

    // Hold the area lock so the trash sweep cannot take it.
    let lock_path = area_dir.join(".barge").join("area.lock");
    let _held = barge::testing::hold_path_exclusive(&lock_path).unwrap();

    // A tiny budget bounds the lock wait; the pass skips the area with a kept
    // reason instead of blocking.
    let skipped = barge
        .maintain(MaintainOptions::new().budget(Duration::from_millis(50)))
        .unwrap();
    assert!(!skipped.complete);
    assert!(trashed.exists());
    assert!(
        skipped
            .kept
            .iter()
            .any(|kept| kept.reason.contains("area lock held")),
        "kept: {:?}",
        skipped.kept
    );

    // Releasing the lock lets the next run resume where the pass stopped.
    drop(_held);
    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(report.complete);
    assert!(report.resumed);
    assert!(!trashed.exists());
}

#[test]
fn maintain_deletes_wide_straggler_under_a_low_open_file_limit() {
    const CHILD_ENV: &str = "BARGE_WIDE_STRAGGLER_CHILD";
    if std::env::var_os(CHILD_ENV).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("maintain_deletes_wide_straggler_under_a_low_open_file_limit")
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child test failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        return;
    }

    // Lower the soft descriptor limit in this child process only, so other
    // tests never inherit it.
    // SAFETY: zeroed rlimit is a valid output buffer for getrlimit.
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: getrlimit writes one rlimit into the valid buffer.
    let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    assert_eq!(read, 0);
    let wanted = 96 as libc::rlim_t;
    let soft = wanted.min(limit.rlim_max);
    assert!(soft >= 32, "unexpectedly low open-file limit {soft}");
    limit.rlim_cur = soft;
    // SAFETY: setrlimit applies this child-only soft limit with its unchanged hard limit.
    let applied = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    assert_eq!(applied, 0);

    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-wide-straggler", now_ms);
    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec![],
        })
        .unwrap();

    let wide = mount.join("scratch/wide-leftover");
    fs::create_dir(&wide).unwrap();
    // More subfolders than the open-file limit, while staying inside the
    // 1,000-entry complete-walk bound (directories plus their files).
    let width = usize::try_from(soft).unwrap() * 3;
    for index in 0..width {
        let dir = wide.join(format!("dir-{index:04}"));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("old.bin");
        fs::write(&file, b"old").unwrap();
        set_mtime(&file, now_ms - eight_days_ms);
        set_mtime(&dir, now_ms - eight_days_ms);
    }
    set_mtime(&wide, now_ms - eight_days_ms);

    let report = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(
        report.complete,
        "wide straggler pass was not complete: {report:?}"
    );
    assert!(!wide.exists(), "wide straggler tree must be deleted");
    assert!(report.stragglers.iter().any(|candidate| {
        candidate.path == wide && candidate.action == StragglerAction::Deleted
    }));
    let last = barge.last_maintain().unwrap().unwrap();
    assert!(last.complete);
    assert!(last.error.is_none(), "unexpected error: {:?}", last.error);
}

#[test]
fn maintain_reports_a_straggler_inspection_failure_not_a_clean_run() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-inspection-failure", now_ms);
    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec![],
        })
        .unwrap();

    // A tree deeper than the walk's depth cap cannot be inspected to a decision.
    let deep = mount.join("scratch/too-deep");
    let mut paths = vec![deep.clone()];
    fs::create_dir(&deep).unwrap();
    let mut leaf = deep.clone();
    for _ in 0..132 {
        leaf = leaf.join("d");
        fs::create_dir(&leaf).unwrap();
        paths.push(leaf.clone());
    }
    for path in paths.iter().rev() {
        set_mtime(path, now_ms - eight_days_ms);
    }

    let error = barge.maintain(MaintainOptions::new()).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("too-deep") && message.contains("exceeds max depth"),
        "inspection failure should name the entry and reason: {message}"
    );
    assert!(deep.exists(), "an uninspected leftover is retained");

    let last = barge.last_maintain().unwrap().unwrap();
    assert!(
        !last.complete,
        "failure must not be recorded as a clean run"
    );
    let recorded = last.error.as_deref().expect("reason must be recorded");
    assert!(recorded.contains("too-deep"), "{recorded}");
    assert!(recorded.contains("exceeds max depth"), "{recorded}");
    assert!(last.straggler_scan_incomplete);
    assert_eq!(last.straggler_pending_count, 1);
}

#[test]
fn maintain_preserves_both_a_sweep_error_and_an_inspection_failure() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, _clock, barge) =
        setup_straggler_fixture("maintain-combined-errors", now_ms);
    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec![],
        })
        .unwrap();

    // A sweep error in an area's trash.
    let area = barge.area(AreaSpec::new("ns", "alpha", "Stash")).unwrap();
    let seed = area.create_root("seed").unwrap();
    let trash = seed.path.parent().unwrap().join(".trash");
    let _ = fs::remove_dir_all(&trash);
    fs::write(&trash, b"not-a-dir").unwrap();

    // And an inspection failure in the scratch straggler sweep.
    let deep = mount.join("scratch/too-deep");
    let mut paths = vec![deep.clone()];
    fs::create_dir(&deep).unwrap();
    let mut leaf = deep.clone();
    for _ in 0..132 {
        leaf = leaf.join("d");
        fs::create_dir(&leaf).unwrap();
        paths.push(leaf.clone());
    }
    for path in paths.iter().rev() {
        set_mtime(path, now_ms - eight_days_ms);
    }

    let error = barge.maintain(MaintainOptions::new()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("cannot list the trash at"), "{message}");
    assert!(message.contains("too-deep"), "{message}");
    assert!(message.contains("exceeds max depth"), "{message}");

    let last = barge.last_maintain().unwrap().unwrap();
    assert!(!last.complete);
    let recorded = last
        .error
        .as_deref()
        .expect("both reasons must be recorded");
    assert!(recorded.contains("cannot list the trash at"), "{recorded}");
    assert!(recorded.contains("too-deep"), "{recorded}");
    assert!(recorded.contains("exceeds max depth"), "{recorded}");
    assert!(last.straggler_scan_incomplete);
    assert_eq!(last.straggler_pending_count, 1);
}

#[test]
fn maintain_preserves_both_an_entry_error_and_an_inspection_failure() {
    let now_ms = 10_000_000_000_u64;
    let eight_days_ms = 8 * 24 * 60 * 60 * 1000_u64;
    let (_temp, mount, _state, clock, barge) =
        setup_straggler_fixture("maintain-entry-and-inspection-errors", now_ms);
    barge
        .set_maintain_config(&MaintainConfig {
            schema: None,
            budget_s: None,
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 7 * 24 * 60 * 60,
            straggler_exclude: vec![],
        })
        .unwrap();

    // An expired scratch root whose area cannot create its trash makes
    // `sweep_scratch_bounded` record a per-entry keep_error failure.
    let scratch = barge.scratch("Stash", "zeta").unwrap();
    let _expired = scratch.create("old", Duration::from_secs(60)).unwrap();
    let scratch_area = mount.join("scratch/zeta");
    let trash = scratch_area.join(".trash");
    let _ = fs::remove_dir_all(&trash);
    fs::write(&trash, b"not-a-dir").unwrap();
    clock.advance(120_000);

    // And an inspection failure in the scratch straggler sweep.
    let deep = mount.join("scratch/too-deep");
    let mut paths = vec![deep.clone()];
    fs::create_dir(&deep).unwrap();
    let mut leaf = deep.clone();
    for _ in 0..132 {
        leaf = leaf.join("d");
        fs::create_dir(&leaf).unwrap();
        paths.push(leaf.clone());
    }
    for path in paths.iter().rev() {
        set_mtime(path, now_ms - eight_days_ms);
    }

    let error = barge.maintain(MaintainOptions::new()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("cannot create the trash at"), "{message}");
    assert!(message.contains("too-deep"), "{message}");
    assert!(message.contains("exceeds max depth"), "{message}");

    let last = barge.last_maintain().unwrap().unwrap();
    assert!(!last.complete);
    let recorded = last
        .error
        .as_deref()
        .expect("both reasons must be recorded");
    assert!(
        recorded.contains("cannot create the trash at"),
        "{recorded}"
    );
    assert!(recorded.contains("too-deep"), "{recorded}");
    assert!(recorded.contains("exceeds max depth"), "{recorded}");
    assert!(last.straggler_scan_incomplete);
    assert_eq!(last.straggler_pending_count, 1);
}

#[test]
fn maintain_usage_stops_at_its_reserved_deadline() {
    let temp = TempDir::new("maintain-usage-cap").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    // Each monotonic read advances 100ms against a 10s budget. Usage runs
    // after the sweep and stops at the overall deadline.
    let clock = Arc::new(SteppingClock::new(1_000_000, 100));
    let barge = Barge::open_with(&state, os, clock.clone()).unwrap();
    barge
        .register_volume(VolumeRegistration::new("Stash", &mount))
        .unwrap();

    // Far more top-level folders than the 10s budget can measure.
    for i in 0..100 {
        let dir = mount.join(format!("loose-{i:03}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("data.bin"), vec![b'y'; 1024]).unwrap();
    }

    let report = barge
        .maintain(MaintainOptions::new().budget(Duration::from_secs(10)))
        .unwrap();
    assert!(report.complete);
    let usage = barge.usage().unwrap().expect("usage must be measured");
    assert_eq!(usage.volumes.len(), 1);
    // The scan stopped at the deadline instead of measuring everything.
    assert!(
        usage.volumes[0].entries.len() < 100,
        "usage ran past its deadline: {} entries",
        usage.volumes[0].entries.len()
    );
}
