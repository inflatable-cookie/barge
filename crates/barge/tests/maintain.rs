#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use barge::testing::TempDir;
use barge::{
    Absent, AreaSpec, Barge, Class, Clock, ErrorKind, FakeOs, MaintainOptions, ManualClock, Mode,
    Os, Placement, RamRegistration, VolumeRegistration,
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
fn maintain_pauses_and_resumes_mid_trash_and_rejects_zero_budget() {
    let temp = TempDir::new("maintain-trash-resume").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    let clock = Arc::new(SteppingClock::new(1_000_000, 1_000));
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

    let area = barge.area(AreaSpec::new("oxide", "pool", "Stash")).unwrap();
    let mut trashed = Vec::new();
    for i in 0..3 {
        let root = area.create_root(&format!("slot-{i}")).unwrap();
        let trash_dir = root.path.parent().unwrap().join(".trash");
        fs::create_dir_all(&trash_dir).unwrap();
        let dst = trash_dir.join(format!("entry-{i}-{}", root.folder));
        fs::rename(&root.path, &dst).unwrap();
        trashed.push(dst);
    }

    let opts = MaintainOptions::new().budget(Duration::from_millis(1000));
    let r1 = barge.maintain(opts).unwrap();
    assert!(!r1.complete);
    assert_eq!(r1.reclaimed_entries, 1);
    assert!(!trashed[0].exists());
    assert!(trashed[1].exists());
    assert!(trashed[2].exists());

    let r2 = barge.maintain(opts).unwrap();
    assert!(!r2.complete);
    assert!(r2.resumed);
    assert_eq!(r2.reclaimed_entries, 1);
    assert!(!trashed[1].exists());
    assert!(trashed[2].exists());

    let r3 = barge.maintain(opts).unwrap();
    assert!(r3.complete);
    assert!(r3.resumed);
    assert_eq!(r3.reclaimed_entries, 1);
    assert!(!trashed[2].exists());
}

#[test]
fn maintain_walks_undeletable_trash_entry_once_and_reclaims_following_entries() {
    let temp = TempDir::new("maintain-stuck-trash").unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();

    let os = Arc::new(FakeOs::with_volume(&mount, DISK_UUID_A, 20 * GIB));
    // Each monotonic check advances 10s against a 60s budget: looping on an
    // undeletable entry would burn the whole budget on repeats before moving on.
    let clock = Arc::new(SteppingClock::new(1_000_000, 10_000));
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
