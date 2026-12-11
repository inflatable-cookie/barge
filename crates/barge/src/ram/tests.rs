use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::testing::TempDir;
use crate::{
    Absent, Class, ErrorKind, FakeOs, ManualClock, Placement, Root, Scratch, VolumeRegistration,
};

const GIB: u64 = 1 << 30;
const RAM_UUID: &str = "CAFEBABE-1111-2222-3333-111111111111";
const DISK_UUID: &str = "12345678-1111-2222-3333-111111111111";

#[derive(Debug)]
struct Platform {
    mounts: PathBuf,
    os: FakeOs,
    creates: AtomicU32,
    remounts: AtomicU32,
    create_fails: AtomicBool,
}

impl Os for Platform {
    fn volume_identity(&self, mount: &Path) -> Result<Option<String>> {
        self.os.volume_identity(mount)
    }

    fn free_bytes(&self, path: &Path) -> Result<u64> {
        self.os.free_bytes(path)
    }

    fn managed_ram_mount(&self, label: &str) -> PathBuf {
        self.mounts.join(label)
    }

    fn is_ram_mount(&self, mount: &Path) -> Result<bool> {
        Ok(self.volume_identity(mount)?.as_deref() == Some(RAM_UUID))
    }

    fn create_ram_disk(&self, mount: &Path, _size: u64, id: &str) -> Result<()> {
        if self.create_fails.load(Ordering::Relaxed) {
            return Err(Error::refused("RAM attach unavailable"));
        }
        fs::create_dir(mount).unwrap();
        let root = crate::os::open_directory(mount).unwrap();
        remount_without_fsevents(mount, root, || {
            assert_eq!(fs::read(mount.join(".fseventsd/no_log")).unwrap(), b"");
            self.remounts.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(mount, fs::Permissions::from_mode(0o775)).unwrap();
        let directory = crate::os::open_directory(mount)
            .map_err(|error| Error::io("cannot open new RAM volume", mount, &error))?;
        crate::os::set_directory_mode(&directory, 0o755)
            .map_err(|error| Error::io("cannot set new RAM volume permissions", mount, &error))?;
        self.os.add_volume(mount, Some(RAM_UUID), GIB);
        self.creates.fetch_add(1, Ordering::Relaxed);
        write_marker(mount, id, RAM_UUID)
    }

    fn eject_ram_disk(&self, mount: &Path, uuid: &str) -> Result<()> {
        assert_eq!(self.volume_identity(mount)?.as_deref(), Some(uuid));
        fs::remove_dir_all(mount).unwrap();
        self.os.set_uuid(mount, None);
        Ok(())
    }

    fn ram_owners_enforced(&self, mount: &Path) -> Result<Option<bool>> {
        self.os.ram_owners_enforced(mount)
    }
}

struct Fixture {
    _temp: TempDir,
    barge: Barge,
    os: Arc<Platform>,
    clock: Arc<ManualClock>,
    ram: Volume,
    disk: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new("ram-volume").unwrap();
        let disk = temp.path().join("disk");
        fs::create_dir(&disk).unwrap();
        let os = Arc::new(Platform {
            mounts: temp.path().to_path_buf(),
            os: FakeOs::with_volume(&disk, DISK_UUID, 20 * GIB),
            creates: AtomicU32::new(0),
            remounts: AtomicU32::new(0),
            create_fails: AtomicBool::new(false),
        });
        let clock = Arc::new(ManualClock::new(1000));
        let barge = Barge::open_with(temp.path().join("state"), os.clone(), clock.clone()).unwrap();
        barge
            .register_volume(VolumeRegistration::new("Stash", &disk))
            .unwrap();
        let ram = barge
            .register_ram_volume(RamRegistration {
                name: "RAM".into(),
                size_bytes: GIB,
                mount: None,
                reserve_bytes: None,
            })
            .unwrap();
        Self {
            _temp: temp,
            barge,
            os,
            clock,
            ram,
            disk,
        }
    }

    fn preferred(&self, project: &str) -> Result<(Scratch, Root)> {
        self.barge
            .scratch_preferred(&["RAM", "Stash"], project, "test", Duration::from_secs(60))
    }
}

#[test]
fn refuses_conflicting_ram_declarations_without_changing_the_registry() {
    let fixture = Fixture::new();
    let registration = RamRegistration {
        name: "RAM".into(),
        size_bytes: GIB,
        mount: None,
        reserve_bytes: None,
    };
    let specs = || {
        fixture
            .barge
            .volumes()
            .unwrap()
            .iter()
            .map(|volume| volume.spec().clone())
            .collect::<Vec<_>>()
    };
    let before = specs();
    for (request, kind, message) in [
        (
            RamRegistration {
                reserve_bytes: Some(GIB),
                ..registration.clone()
            },
            ErrorKind::Usage,
            "greater than its",
        ),
        (
            RamRegistration {
                size_bytes: 2 * GIB,
                ..registration.clone()
            },
            ErrorKind::Refused,
            "different size or mount",
        ),
        (
            RamRegistration {
                mount: Some(fixture.disk.with_file_name("other")),
                ..registration.clone()
            },
            ErrorKind::Refused,
            "different size or mount",
        ),
        (
            RamRegistration {
                name: "Stash".into(),
                ..registration.clone()
            },
            ErrorKind::Refused,
            "registered as a disk",
        ),
        (
            RamRegistration {
                name: "Other".into(),
                mount: Some(fixture.disk.clone()),
                ..registration
            },
            ErrorKind::Refused,
            "already registered as Stash",
        ),
    ] {
        let error = fixture.barge.register_ram_volume(request).unwrap_err();
        assert_eq!(error.kind(), kind, "{error}");
        assert!(error.message().contains(message), "{error}");
        assert_eq!(specs(), before);
    }
}

#[test]
fn ram_scratch_refuses_layout_relocation_and_adoption() {
    let fixture = Fixture::new();
    let (scratch, root) = fixture.preferred("repo").unwrap();
    assert_eq!(scratch.area().volume().name(), "RAM");
    let error = fixture
        .barge
        .set_layout(
            Class::Builds,
            Placement {
                volume: "RAM".into(),
                path: "builds".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap_err();
    assert!(
        error.message().contains("reserved for scratch requests"),
        "{error}"
    );
    assert!(!fixture
        .barge
        .layout()
        .unwrap()
        .classes
        .contains_key(&Class::Builds));

    let error = fixture
        .barge
        .relocate_area(&scratch.area().key(), "elsewhere/repo")
        .unwrap_err();
    assert!(error.message().contains("fixed folders"), "{error}");
    assert!(root.path.is_dir());
    assert!(!fixture.ram.base().join("elsewhere").exists());

    let unowned = root.path.with_file_name("unowned");
    fs::create_dir(&unowned).unwrap();
    let error = scratch
        .area()
        .adopt_root("unowned", "adopted", "adopted-id")
        .unwrap_err();
    assert!(
        error.message().contains("created with an expiry"),
        "{error}"
    );
    assert_eq!(fs::read_dir(unowned).unwrap().count(), 0);
}

#[test]
fn creates_lazily_reuses_and_recreates_after_loss() {
    let fixture = Fixture::new();
    let volume = &fixture.ram;
    assert_eq!(volume.state().unwrap(), VolumeState::Absent);
    assert_eq!(volume.spec().reserve_bytes, GIB / 4);
    assert_eq!(fixture.os.creates.load(Ordering::Relaxed), 0);

    let (on_ram, first) = fixture.preferred("repo").unwrap();
    assert_eq!(on_ram.area().volume().name(), "RAM");
    assert!(first.path.starts_with(volume.base()));
    assert_eq!(first.expires_unix_ms, Some(61_000));
    let direct = fixture.barge.scratch("RAM", "repo").unwrap();
    assert_eq!(direct.area().key(), on_ram.area().key());
    direct.create("direct", Duration::from_secs(60)).unwrap();
    assert_eq!(fixture.os.creates.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.os.remounts.load(Ordering::Relaxed), 1);

    let mount = &volume.spec().mount;
    fixture.os.eject_ram_disk(mount, RAM_UUID).unwrap();
    assert_eq!(volume.state().unwrap(), VolumeState::Absent);
    assert!(fixture
        .barge
        .sweep_scratch("RAM", None)
        .unwrap()
        .deleted
        .is_empty());
    let (on_ram, next) = fixture.preferred("repo").unwrap();
    assert_eq!(on_ram.area().volume().name(), "RAM");
    assert_ne!(first.id, next.id);
    assert_eq!(fixture.os.creates.load(Ordering::Relaxed), 2);
    assert_eq!(fixture.os.remounts.load(Ordering::Relaxed), 2);
}

#[test]
fn older_managed_volume_prompts_recreation_and_keeps_existing_scratch() {
    let fixture = Fixture::new();
    let mount = &fixture.ram.spec().mount;
    let (_, root) = fixture.preferred("repo").unwrap();
    let journal = mount.join(FSEVENTS_DIR);
    fs::remove_file(journal.join(NO_LOG)).unwrap();
    let log = journal.join("0000000000000001");
    fs::write(&log, b"old journal").unwrap();

    let error = fixture.ram.ensure_ram_mounted().unwrap_err();
    assert!(
        error.message().contains("barge volume eject RAM"),
        "{error}"
    );
    assert_eq!(fixture.ram.state().unwrap(), VolumeState::Present);
    assert!(root.path.is_dir());
    assert_eq!(fs::read(&log).unwrap(), b"old journal");
    assert_eq!(fixture.os.remounts.load(Ordering::Relaxed), 1);
}

#[test]
fn managed_ram_mount_root_is_created_with_mode_0755() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let _ = fixture.preferred("repo").unwrap();

    let mode = fs::metadata(&fixture.ram.spec().mount)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755);
}

#[test]
fn concurrent_first_use_attaches_once() {
    for _ in 0..100 {
        let fixture = Fixture::new();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                start.wait();
                fixture.preferred("other").unwrap().1
            });
            start.wait();
            let local = fixture.preferred("local").unwrap().1;
            let other = other.join().unwrap();
            assert!(local.path.starts_with(fixture.ram.base()));
            assert!(other.path.starts_with(fixture.ram.base()));
        });
        assert_eq!(fixture.os.creates.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn falls_back_for_failed_attach_and_below_reserve() {
    let fixture = Fixture::new();
    fixture.os.create_fails.store(true, Ordering::Relaxed);
    let (scratch, on_disk) = fixture.preferred("repo").unwrap();
    assert_eq!(scratch.area().volume().name(), "Stash");
    assert!(on_disk.path.starts_with(&fixture.disk));

    fixture.os.create_fails.store(false, Ordering::Relaxed);
    fixture.preferred("repo").unwrap();
    let mount = &fixture.ram.spec().mount;
    let reserve = fixture.ram.spec().reserve_bytes;
    for free in [0, reserve - 1] {
        fixture.os.os.set_free(mount, free);
        assert_eq!(
            fixture.preferred("repo").unwrap().0.area().volume().name(),
            "Stash"
        );
    }
    fixture.os.os.set_free(mount, reserve);
    assert_eq!(
        fixture.preferred("repo").unwrap().0.area().volume().name(),
        "RAM"
    );
    assert!(
        on_disk.path.is_dir(),
        "existing fallback roots stay on disk"
    );
}

#[test]
fn absent_ram_and_disk_report_both_without_using_the_layout_fallback() {
    let fixture = Fixture::new();
    let host = fixture.disk.with_file_name("host-fallback");
    fixture
        .barge
        .set_layout(
            Class::Scratch,
            Placement {
                volume: "Stash".into(),
                path: "test-temp".into(),
                absent: Absent::Fallback { path: host.clone() },
                extra: Default::default(),
            },
        )
        .unwrap();
    fixture.os.create_fails.store(true, Ordering::Relaxed);
    fixture.os.os.set_uuid(&fixture.disk, None);
    let error = fixture.preferred("repo").unwrap_err();
    assert!(
        error.message().contains("RAM: RAM attach unavailable"),
        "{error}"
    );
    assert!(
        error.message().contains("Stash: volume Stash is absent"),
        "{error}"
    );
    assert!(!host.exists());
}

#[test]
fn rejects_foreign_missing_copied_and_symlinked_markers() {
    let fixture = Fixture::new();
    let mount = &fixture.ram.spec().mount;
    fs::create_dir(mount).unwrap();
    fixture.os.os.add_volume(mount, Some(DISK_UUID), GIB);
    let marker = mount.join(MARKER);
    for bytes in [
        None,
        Some("foreign".to_string()),
        Some(super::marker(&fixture.ram.spec().uuid, RAM_UUID)),
    ] {
        if let Some(bytes) = bytes {
            fs::write(&marker, bytes).unwrap();
        }
        assert!(matches!(
            fixture.ram.state().unwrap(),
            VolumeState::Mismatch { .. }
        ));
        assert!(fixture.barge.eject_ram_volume("RAM").is_err());
        assert_eq!(
            fixture.preferred("repo").unwrap().0.area().volume().name(),
            "Stash"
        );
    }
    fs::remove_file(&marker).unwrap();
    let outside = fixture.disk.join("forged-marker");
    fs::write(&outside, super::marker(&fixture.ram.spec().uuid, DISK_UUID)).unwrap();
    symlink(&outside, &marker).unwrap();
    assert!(fixture.barge.eject_ram_volume("RAM").is_err());
    assert!(outside.is_file());
    assert_eq!(fixture.os.creates.load(Ordering::Relaxed), 0);
}

#[test]
fn ram_lock_release_is_not_kept_alive_by_a_duplicate_descriptor() {
    let fixture = Fixture::new();
    // A child that another thread spawns keeps a copy of every descriptor open
    // at its fork until it execs; a duplicate in this process is the same.
    let guard = fixture.ram.ram_lock(Mode::Shared).unwrap().unwrap();
    let inherited = guard.file.as_ref().unwrap().try_clone().unwrap();
    drop(guard);
    // Closing alone would keep the shared lock alive through `inherited`; the
    // guard unlocks explicitly, so an exclusive probe lands at once.
    assert!(
        fixture.ram.ram_lock(Mode::Exclusive).unwrap().is_some(),
        "a duplicate descriptor kept the RAM lock after release"
    );
    drop(inherited);
}

#[test]
fn opportunistic_and_explicit_sweep_keep_holds_then_eject() {
    let fixture = Fixture::new();
    let (first, old) = fixture.preferred("first-project").unwrap();
    let (second, held) = fixture.preferred("second-project").unwrap();
    let hold = second.area().hold(&held.id, Mode::Shared).unwrap();
    let error = fixture.barge.eject_ram_volume("RAM").unwrap_err();
    assert!(
        error.message().contains("held"),
        "expected a held-root refusal, got kind {:?}: {error}",
        error.kind()
    );

    fixture.clock.advance(60_000);
    let (third, fresh) = fixture.preferred("third-project").unwrap();
    assert!(!old.path.exists(), "first use sweeps other projects too");
    assert!(first.roots().unwrap().roots.is_empty());
    assert!(held.path.is_dir());
    let report = fixture.barge.sweep_scratch("RAM", None).unwrap();
    assert_eq!(report.kept[0].path, held.path);
    let error = fixture.barge.eject_ram_volume("RAM").unwrap_err();
    assert!(
        error.message().contains("held"),
        "expired holds are still holds; got kind {:?}: {error}",
        error.kind()
    );

    drop(hold);
    let report = fixture
        .barge
        .sweep_scratch("RAM", Some("second-project"))
        .unwrap();
    assert_eq!(report.deleted.len(), 1);
    assert!(!held.path.exists());
    third.area().pin(&fresh.id, "keep scratch").unwrap();
    let error = fixture.barge.eject_ram_volume("RAM").unwrap_err();
    assert!(
        error.message().contains("held"),
        "expected a pinned-root refusal, got kind {:?}: {error}",
        error.kind()
    );
    third.area().unpin(&fresh.id).unwrap();
    fixture.barge.eject_ram_volume("RAM").unwrap();
    assert_eq!(fixture.ram.state().unwrap(), VolumeState::Absent);
    fixture.barge.eject_ram_volume("RAM").unwrap();
}

#[test]
fn removing_a_ram_volume_ejects_the_disk_and_forgets_its_areas() {
    for _ in 0..100 {
        let fixture = Fixture::new();
        let (scratch, root) = fixture.preferred("repo").unwrap();
        let key = scratch.area().key();
        assert_eq!(fixture.ram.state().unwrap(), VolumeState::Present);

        let hold = scratch.area().hold(&root.id, Mode::Shared).unwrap();
        let refused = fixture.barge.remove_volume("RAM").unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Refused, "{refused}");
        assert!(refused.message().contains("a held root"), "{refused}");
        assert_eq!(fixture.barge.volumes().unwrap().len(), 2);
        drop(hold);

        // An idle root refuses it too: forgetting it would leave untracked data.
        let refused = fixture.barge.remove_volume("RAM").unwrap_err();
        assert!(refused.message().contains("an idle root"), "{refused}");
        scratch.area().evict(&root.id).unwrap();

        let removal = fixture.barge.remove_volume("RAM").unwrap();
        assert!(removal.ejected);
        assert_eq!(removal.areas, [key.label()]);
        assert_eq!(fixture.ram.state().unwrap(), VolumeState::Absent);
        assert_eq!(fixture.barge.volumes().unwrap().len(), 1);
        assert!(fixture.barge.find_area(&key.label()).is_err());
        // The disk's data went with the ejected disk; the record is what was
        // forgotten, and the disk itself is detached.
        assert!(!root.path.exists());
        assert!(fixture.barge.remove_volume("RAM").is_err());
    }
}

#[test]
fn tmpfs_mounts_are_verified_and_left_attached() {
    let fixture = Fixture::new();
    let mount = fixture.disk.with_file_name("tmpfs");
    fs::create_dir(&mount).unwrap();
    let volume = fixture
        .barge
        .register_ram_volume(RamRegistration {
            name: "Tmpfs".into(),
            size_bytes: 2 * GIB,
            mount: Some(mount.clone()),
            reserve_bytes: None,
        })
        .unwrap();
    assert_eq!(volume.spec().reserve_bytes, GIB / 2);
    assert_eq!(volume.state().unwrap(), VolumeState::Absent);
    fixture.os.os.add_volume(&mount, Some(RAM_UUID), GIB);
    let scratch = fixture.barge.scratch("Tmpfs", "repo").unwrap();
    let root = scratch.create("run", Duration::from_secs(60)).unwrap();
    assert!(root.path.starts_with(volume.base()));
    assert!(fixture.barge.eject_ram_volume("Tmpfs").is_err());
    assert!(root.path.is_dir());
}

#[test]
fn never_follows_a_symlink_out_of_ram_scratch() {
    let fixture = Fixture::new();
    fixture.preferred("repo").unwrap();
    let outside = fixture.disk.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, fixture.ram.base().join("scratch").join("linked")).unwrap();

    let (scratch, _) = fixture.preferred("linked").unwrap();
    assert_eq!(scratch.area().volume().name(), "Stash");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn short_and_legacy_layouts_validate_and_migrate_with_identity() {
    let fixture = Fixture::new();
    let mut legacy = fixture.ram.spec().clone();
    assert!(legacy.root_dir.is_empty());
    assert!(legacy.validate().is_ok());
    legacy.root_dir = ownership_dir(&legacy.uuid);
    legacy.mount = fixture.os.managed_ram_mount(&legacy.root_dir);
    assert!(legacy.validate().is_ok());
    {
        let _lock = fixture.barge.core.state.lock().unwrap();
        let mut volumes = fixture.barge.core.state.read_volumes().unwrap();
        let index = volumes.iter().position(|spec| spec.name == "RAM").unwrap();
        volumes[index] = legacy.clone();
        fixture.barge.core.state.write_volumes(&volumes).unwrap();
    }
    let registration = RamRegistration {
        name: "RAM".into(),
        size_bytes: GIB,
        mount: None,
        reserve_bytes: None,
    };
    let old_volume = fixture.barge.register_ram_volume(registration).unwrap();
    assert_eq!(old_volume.spec(), &legacy);
    let (scratch, root) = fixture.preferred("nucleus").unwrap();
    let hold = scratch.area().hold(&root.id, Mode::Shared).unwrap();
    assert!(fixture.barge.migrate_ram_volume_short("RAM").is_err());
    assert_eq!(fixture.barge.volume("RAM").unwrap().spec(), &legacy);
    drop(hold);
    let migrated = fixture.barge.migrate_ram_volume_short("RAM").unwrap();
    assert_eq!(migrated.spec().uuid, legacy.uuid);
    assert!(migrated.spec().root_dir.is_empty());
    assert_eq!(migrated.spec().mount.file_name().unwrap(), "barge-ram");
    assert_eq!(migrated.state().unwrap(), VolumeState::Absent);
    assert!(old_volume.ensure_ram_mounted().is_err());
    let scratch = fixture.barge.scratch("RAM", "nucleus").unwrap();
    let new_root = scratch
        .create("abcdefghij", Duration::from_secs(60))
        .unwrap();
    let example =
        Path::new("/Volumes/barge-ram").join(new_root.path.strip_prefix(migrated.base()).unwrap());
    assert!(example.as_os_str().len() < 64, "{}", example.display());
}

#[test]
fn new_short_mount_skips_an_existing_path() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.ram.spec().mount).unwrap();
    let volume = fixture
        .barge
        .register_ram_volume(RamRegistration {
            name: "Other".into(),
            size_bytes: GIB,
            mount: None,
            reserve_bytes: None,
        })
        .unwrap();
    assert_eq!(volume.spec().mount.file_name().unwrap(), "barge-ram-1");
}

#[test]
fn doctor_flags_a_noowners_ram_volume_with_the_eject_fix() {
    let fixture = Fixture::new();
    fixture.preferred("repo").unwrap();
    let mount = fixture.ram.spec().mount.clone();
    let owned = |report: &crate::DoctorReport| {
        report
            .volume_reports
            .iter()
            .find(|volume| volume.name == "RAM")
            .unwrap_or_else(|| panic!("RAM volume missing: {report:?}"))
            .owners_enforced
    };
    let report = fixture.barge.doctor().unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(owned(&report), Some(true));

    // A volume an older Barge created still mounts `noowners`.
    fixture.os.os.set_owners_enforced(&mount, false);
    let report = fixture.barge.doctor().unwrap();
    assert!(!report.ok, "{report:?}");
    assert_eq!(owned(&report), Some(false));
    assert_eq!(report.problems(), 1);

    // The next first use recreates it enforced: eject while idle, then attach.
    fixture.barge.eject_ram_volume("RAM").unwrap();
    fixture.os.os.set_owners_enforced(&mount, true);
    fixture.preferred("repo").unwrap();
    let report = fixture.barge.doctor().unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(owned(&report), Some(true));
}
