//! The area's tests, kept beside the code they exercise so they reach the
//! crate's test seams without widening the library's surface.

use super::*;
use crate::hold::{hold_lock_path, push_lock_hook, push_lock_open_hook, ReleaseSize};
use crate::{Barge, ManualClock, VolumeRegistration};
use std::cell::{Cell, RefCell};
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// The bytes a file is charged for, as a measured tree counts them.
fn allocated(path: &std::path::Path) -> u64 {
    fs::symlink_metadata(path).unwrap().blocks() * 512
}

fn fixture() -> (crate::testing::TempDir, Barge) {
    fixture_with_space(0, 1)
}

fn fixture_with_space(free: u64, reserve: u64) -> (crate::testing::TempDir, Barge) {
    let temp = crate::testing::TempDir::new("identity").unwrap();
    let mount = temp.folder("mount").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(crate::os::FakeOs::new());
    os.add_volume(
        mount.clone(),
        Some("11111111-2222-3333-4444-555555555555"),
        free,
    );
    let barge = Barge::open_with(state, os, Arc::new(ManualClock::new(1000))).unwrap();
    barge
        .register_volume(
            VolumeRegistration::new("disk", mount)
                .reserve_bytes(reserve)
                .floor_bytes(0),
        )
        .unwrap();
    (temp, barge)
}

#[test]
fn adopting_many_roots_does_not_walk_root_bytes() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    for index in 0..24 {
        let folder = format!("root-{index}");
        let path = directory.join(&folder);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("data"), b"large enough to expose a walk").unwrap();
    }
    crate::root::reset_tree_bytes_calls();
    for index in 0..24 {
        area.adopt_root(
            &format!("root-{index}"),
            "adopted",
            &format!("root-{index}"),
        )
        .unwrap();
    }
    assert_eq!(crate::root::tree_bytes_calls(), 0);
}

#[test]
fn metadata_listing_matches_full_listing_except_for_bytes() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("data"), b"payload").unwrap();
    let expected_bytes =
        allocated(&root.path.join(root::MARKER_NAME)) + allocated(&root.path.join("data"));
    let metadata = area.list_without_bytes().unwrap();
    let full = area.list().unwrap();
    assert_eq!(metadata.stragglers, full.stragglers);
    let mut metadata_root = metadata.get(&root.id).unwrap().clone();
    let mut full_root = full.get(&root.id).unwrap().clone();
    metadata_root.bytes = 0;
    full_root.bytes = 0;
    assert_eq!(metadata_root, full_root);
    assert_eq!(full.get(&root.id).unwrap().bytes, expected_bytes);
}

#[test]
fn prune_above_reserve_without_soft_caps_does_not_list_or_walk() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("data"), b"payload").unwrap();
    crate::root::reset_tree_bytes_calls();
    reset_list_calls();
    assert!(barge.prune("disk", false).unwrap().evicted.is_empty());
    assert_eq!(list_calls(), 0);
    assert_eq!(crate::root::tree_bytes_calls(), 0);
}

#[test]
fn reserve_prune_never_walks_the_root_it_evicts() {
    let (_temp, barge) = fixture_with_space(0, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("data"), b"payload larger than reserve").unwrap();
    crate::root::reset_tree_bytes_calls();
    let report = barge.prune("disk", false).unwrap();
    assert_eq!(report.evicted.len(), 1);
    // The deletion counts the bytes it removes, so no separate walk runs while
    // the hold lock and the area lock are held.
    assert_eq!(crate::root::tree_bytes_calls(), 0);
    assert!(report.evicted[0].bytes >= 16, "the deleted data is counted");
}

#[test]
fn a_release_skips_the_size_record_when_the_area_lock_is_busy() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("data"), b"payload").unwrap();
    let directory = root.path.parent().unwrap().to_path_buf();
    let held = area.hold(&root.id, Mode::Exclusive).unwrap();
    let busy = AreaLock::acquire(&directory).unwrap();
    let started = std::time::Instant::now();
    drop(held);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a release never waits on the area lock"
    );
    drop(busy);
    let activity = directory.join(BARGE_DIR).join(ACTIVITY_DIR);
    assert_eq!(
        hold::read_activity_bytes(&activity, &root.id),
        None,
        "a skipped record leaves no size behind"
    );
}

#[test]
fn hold_release_records_root_size_and_soft_cap_reuses_it() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge
        .area(AreaSpec::new("test", "roots", "disk").soft_cap_bytes(Some(20_000)))
        .unwrap();
    let recorded = area.create_root("recorded").unwrap();
    fs::write(recorded.path.join("data"), b"known").unwrap();
    let recorded_bytes =
        allocated(&recorded.path.join(root::MARKER_NAME)) + allocated(&recorded.path.join("data"));
    drop(area.hold(&recorded.id, Mode::Exclusive).unwrap());
    let activity = recorded
        .path
        .parent()
        .unwrap()
        .join(BARGE_DIR)
        .join(ACTIVITY_DIR);
    assert_eq!(
        hold::read_activity_bytes(&activity, &recorded.id),
        Some(recorded_bytes)
    );

    let unknown = area.create_root("unknown").unwrap();
    fs::write(unknown.path.join("data"), b"unknown").unwrap();
    let unknown_bytes =
        allocated(&unknown.path.join(root::MARKER_NAME)) + allocated(&unknown.path.join("data"));
    crate::root::reset_tree_bytes_calls();
    barge.prune("disk", true).unwrap();
    assert_eq!(crate::root::tree_bytes_calls(), 1);
    assert_eq!(hold::read_activity_bytes(&activity, &unknown.id), None);

    crate::root::reset_tree_bytes_calls();
    barge.prune("disk", false).unwrap();
    assert_eq!(crate::root::tree_bytes_calls(), 1);
    assert_eq!(
        hold::read_activity_bytes(&activity, &unknown.id),
        Some(unknown_bytes)
    );
}

/// A root with one file in it, for the release tests below.
fn root_with_data(area: &Area, label: &str) -> Root {
    let root = area.create_root(label).unwrap();
    fs::write(root.path.join("data"), b"known").unwrap();
    root
}

fn activity_dir_of(root: &Root) -> PathBuf {
    root.path
        .parent()
        .unwrap()
        .join(BARGE_DIR)
        .join(ACTIVITY_DIR)
}

#[test]
fn release_with_a_measured_size_records_it_without_a_walk() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = root_with_data(&area, "measured");
    let size = crate::root::tree_bytes(&root.path);
    assert!(!size.approximate);
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();

    crate::root::reset_tree_bytes_calls();
    hold.release(ReleaseSize::Measured(size));

    assert_eq!(crate::root::tree_bytes_calls(), 0, "no walk on release");
    assert_eq!(
        hold::read_activity_bytes(&activity_dir_of(&root), &root.id),
        Some(size.bytes)
    );
}

#[test]
fn release_with_an_incomplete_size_records_unknown_and_clears_an_exact_one() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = root_with_data(&area, "incomplete");
    drop(area.hold(&root.id, Mode::Exclusive).unwrap());
    let activity = activity_dir_of(&root);
    assert!(hold::read_activity_bytes(&activity, &root.id).is_some());

    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    crate::root::reset_tree_bytes_calls();
    hold.release(ReleaseSize::Measured(TreeSize {
        bytes: 1,
        approximate: true,
    }));

    assert_eq!(crate::root::tree_bytes_calls(), 0, "no walk on release");
    assert_eq!(
        hold::read_activity_bytes(&activity, &root.id),
        None,
        "an incomplete size is never recorded as exact, and clears the earlier one"
    );
}

#[test]
fn release_unmeasured_clears_an_earlier_exact_size() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = root_with_data(&area, "unmeasured");
    drop(area.hold(&root.id, Mode::Exclusive).unwrap());
    let activity = activity_dir_of(&root);
    assert!(hold::read_activity_bytes(&activity, &root.id).is_some());

    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    crate::root::reset_tree_bytes_calls();
    hold.release(ReleaseSize::Unmeasured);

    assert_eq!(crate::root::tree_bytes_calls(), 0, "no walk on release");
    assert_eq!(hold::read_activity_bytes(&activity, &root.id), None);
}

#[test]
fn plain_drop_walks_the_root_once() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = root_with_data(&area, "dropped");
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();

    crate::root::reset_tree_bytes_calls();
    drop(hold);

    assert_eq!(crate::root::tree_bytes_calls(), 1);
    assert!(hold::read_activity_bytes(&activity_dir_of(&root), &root.id).is_some());
}

#[test]
fn release_records_the_release_time() {
    let temp = crate::testing::TempDir::new("release-time").unwrap();
    let mount = temp.folder("mount").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(crate::os::FakeOs::new());
    os.add_volume(
        mount.clone(),
        Some("11111111-2222-3333-4444-555555555555"),
        10,
    );
    let clock = Arc::new(ManualClock::new(1000));
    let barge = Barge::open_with(state, os, clock.clone()).unwrap();
    barge
        .register_volume(
            VolumeRegistration::new("disk", mount)
                .reserve_bytes(1)
                .floor_bytes(0),
        )
        .unwrap();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("timed").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    let activity = activity_dir_of(&root);
    assert_eq!(hold::read_activity(&activity, &root.id), Some(1000));

    clock.set(5000);
    hold.release(ReleaseSize::Unmeasured);

    assert_eq!(hold::read_activity(&activity, &root.id), Some(5000));
}

#[test]
fn a_waiter_gets_the_lock_after_an_explicit_release() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("waited").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiter = area.clone();
    let id = root.id.clone();
    std::thread::spawn(move || {
        let acquired = waiter.hold(&id, Mode::Exclusive).is_ok();
        let _ = sender.send(acquired);
    });

    hold.release(ReleaseSize::Unmeasured);

    assert_eq!(receiver.recv_timeout(Duration::from_secs(10)), Ok(true));
}

#[test]
fn an_inheritable_release_keeps_the_root_held_for_a_child() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("inherited").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    hold.set_inheritable(true).unwrap();
    // A forked child that inherited the descriptor keeps it open like this.
    let child = hold.duplicate_descriptor().unwrap();

    hold.release(ReleaseSize::Unmeasured);
    assert!(
        area.try_hold_once(&root.id, Mode::Exclusive)
            .unwrap()
            .is_none(),
        "the child's descriptor keeps the root held"
    );

    drop(child);
    assert!(area
        .try_hold_once(&root.id, Mode::Exclusive)
        .unwrap()
        .is_some());
}

#[test]
fn an_explicit_release_unlocks_even_with_a_copied_descriptor() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("copied").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    // A copy a forked child holds open before exec, in a hold never made
    // inheritable: the explicit release must not leave the root locked.
    let copy = hold.duplicate_descriptor().unwrap();

    hold.release(ReleaseSize::Unmeasured);

    assert!(area
        .try_hold_once(&root.id, Mode::Exclusive)
        .unwrap()
        .is_some());
    drop(copy);
}

#[test]
fn release_does_not_record_a_root_replaced_while_held() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let dir = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(dir.join("slot")).unwrap();
    let root = area.adopt_root("slot", "slot", "same-id").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    let other = area.clone();
    let replacement = root.path.clone();
    crate::hold::DROP_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            other.evict("same-id").unwrap();
            fs::create_dir(&replacement).unwrap();
            fs::write(replacement.join("data"), vec![1; 100]).unwrap();
            other.adopt_root("slot", "slot", "same-id").unwrap();
        }))
    });

    hold.release(ReleaseSize::Measured(TreeSize {
        bytes: 1,
        approximate: false,
    }));

    let activity = dir.join(BARGE_DIR).join(ACTIVITY_DIR);
    assert_eq!(hold::read_activity_bytes(&activity, "same-id"), None);
}

fn replace_on_resolve(area: &Area, root: &Root) -> Rc<RefCell<Option<crate::hold::Hold>>> {
    let held = Rc::new(RefCell::new(None));
    let saved = held.clone();
    let area = area.clone();
    let root = root.clone();
    EVICT_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            area.evict(&root.id).unwrap();
            fs::create_dir(&root.path).unwrap();
            fs::write(root.path.join("contents"), b"keep").unwrap();
            area.adopt_root(&root.folder, "replacement", "replacement-id")
                .unwrap();
            area.pin("replacement-id", "keep").unwrap();
            *saved.borrow_mut() = Some(area.hold("replacement-id", Mode::Shared).unwrap());
        }))
    });
    held
}

fn assert_replacement(area: &Area, root: &Root, held: &Rc<RefCell<Option<crate::hold::Hold>>>) {
    assert_eq!(fs::read(root.path.join("contents")).unwrap(), b"keep");
    let listing = area.list().unwrap();
    let replacement = listing.get("replacement-id").unwrap();
    assert!(replacement.held && replacement.pinned);
    assert!(held.borrow().is_some());
}

#[test]
fn stale_eviction_keeps_replacement_with_hold_and_pin() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let held = replace_on_resolve(&area, &root);
    assert!(area.evict(&root.id).is_err());
    assert_replacement(&area, &root, &held);
}

#[test]
fn changed_missing_and_symlinked_markers_refuse_eviction() {
    for change in 0..3 {
        let (_temp, barge) = fixture();
        let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
        let root = area.create_root("slot").unwrap();
        let path = root.path.clone();
        EVICT_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let marker = path.join(root::MARKER_NAME);
                if change == 0 {
                    let mut value = match read_marker(&path) {
                        MarkerRead::Valid(value) => value,
                        _ => panic!("marker"),
                    };
                    value.label = "changed".to_string();
                    root::write_marker(&path, &value).unwrap();
                } else if change == 1 {
                    fs::remove_file(marker).unwrap();
                } else {
                    let target = path.join("marker-copy");
                    fs::rename(&marker, &target).unwrap();
                    std::os::unix::fs::symlink(target, marker).unwrap();
                }
            }))
        });
        assert!(area.evict(&root.id).is_err());
        assert!(root.path.is_dir());
    }
}

#[test]
fn prune_and_scratch_sweep_keep_replacements() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let held = replace_on_resolve(&area, &root);
    assert!(barge.prune("disk", false).unwrap().evicted.is_empty());
    assert_replacement(&area, &root, &held);
    drop(held);

    let scratch = barge.scratch("disk", "project").unwrap();
    let root = scratch.create("run", Duration::ZERO).unwrap();
    let held = replace_on_resolve(scratch.area(), &root);
    assert!(scratch.sweep().unwrap().deleted.is_empty());
    assert_replacement(scratch.area(), &root, &held);
}

fn lock_file(area_path: &std::path::Path, id: &str) -> PathBuf {
    area_path
        .join(BARGE_DIR)
        .join(LOCKS_DIR)
        .join(format!("{id}.lock"))
}

fn directory_of(root: &Root) -> PathBuf {
    root.path.parent().unwrap().to_path_buf()
}

#[test]
fn a_pin_that_resolves_to_an_evicted_root_is_refused() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let hook_area = area.clone();
    let hook_id = root.id.clone();
    PIN_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            hook_area.evict(&hook_id).unwrap();
        }))
    });

    let error = area.pin(&root.id, "selected output").unwrap_err();

    assert_eq!(error.kind(), crate::error::ErrorKind::Refused);
    assert!(!root.path.exists(), "the eviction in between stands");
    let pin = directory_of(&root)
        .join(BARGE_DIR)
        .join(PINS_DIR)
        .join(format!("{}.json", root.id));
    assert!(!pin.exists(), "no pin names a root that is gone");
}

#[test]
fn a_hold_that_wakes_on_a_replaced_lock_file_takes_the_current_one() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let path = lock_file(&directory_of(&root), &root.id);
    // An eviction unlinks the lock while it holds it, and a caller-chosen
    // folder re-adopted with the same id makes the path name a new file.
    let replaced = path.clone();
    push_lock_hook(move || {
        fs::remove_file(&replaced).unwrap();
        fs::write(&replaced, b"").unwrap();
    });

    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();

    let probe = File::open(&path).unwrap();
    assert!(
        !crate::os::flock(&probe, Mode::Exclusive, false).unwrap(),
        "the hold is visible on the file the path names"
    );
    drop(hold);
    let mut freed = false;
    for attempt in 0..HOLD_ATTEMPTS {
        if crate::os::flock(&probe, Mode::Exclusive, false).unwrap() {
            freed = true;
            break;
        }
        if attempt + 1 < HOLD_ATTEMPTS {
            std::thread::sleep(HOLD_RETRY_STEP);
        }
    }
    assert!(freed, "dropping the hold frees that same file");
}

#[test]
fn a_lock_file_replaced_twice_is_refused() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let path = lock_file(&directory_of(&root), &root.id);
    for _ in 0..2 {
        let replaced = path.clone();
        push_lock_hook(move || {
            fs::remove_file(&replaced).unwrap();
            fs::write(&replaced, b"").unwrap();
        });
    }

    let error = area.hold(&root.id, Mode::Exclusive).unwrap_err();

    assert_eq!(error.kind(), crate::error::ErrorKind::UnknownState);
    assert!(area.try_hold(&root.id, Mode::Exclusive).unwrap().is_some());
}

#[test]
fn drop_after_eviction_does_not_write_activity_for_replacement() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let dir = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(dir.join("slot")).unwrap();
    let root = area.adopt_root("slot", "slot", "same-id").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    let other = area.clone();
    let replacement = root.path.clone();
    crate::hold::DROP_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            other.evict("same-id").unwrap();
            fs::create_dir(&replacement).unwrap();
            fs::write(replacement.join("data"), vec![1; 100]).unwrap();
            other.adopt_root("slot", "slot", "same-id").unwrap();
        }))
    });
    drop(hold);
    let activity = dir.join(BARGE_DIR).join(ACTIVITY_DIR);
    assert_eq!(hold::read_activity_bytes(&activity, "same-id"), None);
    assert!(area.list().unwrap().get("same-id").unwrap().bytes >= 100);
}

#[test]
fn deletion_error_is_returned_after_rename() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    crate::trash::FAIL_DELETE.with(|flag| flag.set(true));
    let error = area.evict(&root.id).unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::Io);
    assert!(error.message().contains("trash"));
    assert!(!root.path.exists());
}

#[test]
fn adoptions_on_both_locations_serialize_duplicate_ids() {
    use std::sync::Barrier;
    let (temp, barge) = fixture();
    let fallback = temp.path().join("fallback");
    let area = barge
        .area(
            AreaSpec::new("test", "roots", "disk").absent(Absent::Fallback {
                path: fallback.clone(),
            }),
        )
        .unwrap();
    let volume = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(volume.join("one")).unwrap();
    fs::create_dir_all(fallback.join("two")).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let threads: Vec<_> = ["one", "two"]
        .into_iter()
        .map(|name| {
            let area = area.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                ADOPT_HOOK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        barrier.wait();
                    }))
                });
                area.adopt_root(name, "slot", "same-id")
            })
        })
        .collect();
    assert_eq!(
        threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(Result::is_ok)
            .count(),
        1
    );
}

#[test]
fn two_adoptions_of_one_id_cannot_both_win() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    for folder in ["first", "second"] {
        fs::create_dir(directory.join(folder)).unwrap();
    }
    let hook_area = area.clone();
    ADOPT_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            hook_area.adopt_root("first", "slot", "shared-id").unwrap();
        }))
    });

    let error = area.adopt_root("second", "slot", "shared-id").unwrap_err();

    assert_eq!(error.kind(), crate::error::ErrorKind::Refused);
    assert!(error.message().contains("already used"), "{error}");
    assert!(!directory.join("second").join(root::MARKER_NAME).exists());
    assert!(area
        .list_without_bytes()
        .unwrap()
        .get("shared-id")
        .is_some());
}

#[test]
fn a_hold_that_woke_on_an_evicted_lock_file_holds_the_re_adopted_root() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    let folder = directory.join("slot-folder");
    fs::create_dir_all(&folder).unwrap();
    // A caller-chosen folder, so eviction can be followed by a re-adoption
    // with the same ID.
    let root = area.adopt_root("slot-folder", "slot", "shared-id").unwrap();
    fs::write(folder.join("contents"), b"first").unwrap();
    // The waiter opens the lock file; while it is open, the eviction renames
    // the root and unlinks that file, and the folder is re-adopted with the
    // same ID. Only then does the waiter take its lock, on the file the path
    // no longer names.
    let hook_area = area.clone();
    let hook_folder = folder.clone();
    push_lock_open_hook(move || {
        hook_area.evict("shared-id").unwrap();
        fs::create_dir(&hook_folder).unwrap();
        fs::write(hook_folder.join("contents"), b"second").unwrap();
        hook_area
            .adopt_root("slot-folder", "slot", "shared-id")
            .unwrap();
    });

    let hold = area.hold("shared-id", Mode::Exclusive).unwrap();

    assert_eq!(hold.root_id(), "shared-id");
    assert_eq!(
        area.resolve("shared-id").unwrap().path,
        folder,
        "the hold is on the re-adopted root"
    );
    assert_eq!(
        fs::read(folder.join("contents")).unwrap(),
        b"second",
        "the re-adopted root is the one that survived"
    );
    assert!(
        area.try_hold("shared-id", Mode::Exclusive)
            .unwrap()
            .is_none(),
        "another holder cannot take the root: the lock is visible"
    );
    let error = area.evict("shared-id").unwrap_err();
    assert!(
        error.message().contains("held"),
        "eviction sees the hold: {error}"
    );
    drop(hold);
    area.evict("shared-id").unwrap();
    assert!(!folder.exists(), "the released root is evictable again");
    assert_eq!(root.id, "shared-id");
}

#[test]
fn dropping_a_hold_releases_it_despite_a_duplicate_descriptor() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    // A duplicate of the hold descriptor, as a forked child would hold it
    // across the drop until it execs.
    let raw = hold.raw_fd().unwrap();
    // SAFETY: `raw` is the live descriptor of `hold`, which stays alive
    // across the dup; the new descriptor is owned by the File below.
    #[allow(unsafe_code)]
    let duplicated = unsafe { libc::dup(raw) };
    assert!(
        duplicated >= 0,
        "dup failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `duplicated` is the fresh descriptor dup just returned.
    #[allow(unsafe_code)]
    let inherited = unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(duplicated) };
    drop(hold);
    // The hold was never made inheritable, so its drop must unlock
    // explicitly: the duplicate alone must not keep the root held.
    area.evict(&root.id).unwrap();
    assert!(!root.path.exists(), "the released root is evictable again");
    drop(inherited);
}

#[test]
fn a_hold_that_woke_on_an_evicted_lock_file_does_not_hold_a_missing_root() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    // The same window without the re-adoption: the root is gone by the time
    // the waiter looks at it, so it must not report a hold.
    let hook_area = area.clone();
    let hook_id = root.id.clone();
    push_lock_open_hook(move || {
        hook_area.evict(&hook_id).unwrap();
    });

    let error = area.hold(&root.id, Mode::Exclusive).unwrap_err();

    assert_eq!(error.kind(), crate::error::ErrorKind::NotFound);
    assert!(!root.path.exists());
}

#[test]
fn try_hold_once_returns_none_for_a_held_root() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let _held = area.hold(&root.id, Mode::Exclusive).unwrap();
    let attempts = Rc::new(Cell::new(0));
    for _ in 0..HOLD_ATTEMPTS {
        let attempts = attempts.clone();
        push_lock_open_hook(move || attempts.set(attempts.get() + 1));
    }

    assert!(
        area.try_hold_once(&root.id, Mode::Exclusive)
            .unwrap()
            .is_none(),
        "one failed attempt reports the root as busy"
    );
    assert_eq!(attempts.get(), 1, "the probe opens the lock only once");
}

#[test]
fn try_hold_once_refuses_a_replaced_lock_without_retrying() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    let folder = directory.join("slot-folder");
    fs::create_dir_all(&folder).unwrap();
    area.adopt_root("slot-folder", "slot", "shared-id").unwrap();

    let attempts = Rc::new(Cell::new(0));
    let replacing = Rc::new(Cell::new(false));
    for _ in 0..HOLD_ATTEMPTS {
        let attempts = attempts.clone();
        let replacing = replacing.clone();
        push_lock_open_hook(move || {
            if !replacing.get() {
                attempts.set(attempts.get() + 1);
            }
        });
    }

    let race_area = area.clone();
    let race_folder = folder.clone();
    let attempts_in_race = attempts.clone();
    let replacing_in_race = replacing.clone();
    push_lock_open_hook(move || {
        attempts_in_race.set(attempts_in_race.get() + 1);
        replacing_in_race.set(true);
        race_area.evict("shared-id").unwrap();
        fs::create_dir(&race_folder).unwrap();
        race_area
            .adopt_root("slot-folder", "replacement", "shared-id")
            .unwrap();
        replacing_in_race.set(false);
    });

    let error = area
        .try_hold_once("shared-id", Mode::Exclusive)
        .unwrap_err();

    assert_eq!(error.kind(), crate::error::ErrorKind::UnknownState);
    assert_eq!(attempts.get(), 1, "the stale descriptor is not retried");
    assert_eq!(area.resolve("shared-id").unwrap().path, folder);
}

#[test]
fn an_incomplete_measurement_is_never_cached_as_exact() {
    if crate::os::running_as_root() {
        return; // Root reads a 0o000 folder, so the mode denies nothing.
    }
    use std::os::unix::fs::PermissionsExt;
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge
        .area(AreaSpec::new("test", "roots", "disk").soft_cap_bytes(Some(1)))
        .unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("readable.bin"), vec![b'x'; 16]).unwrap();
    let hidden = root.path.join("hidden");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("unread.bin"), vec![b'x'; 64]).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = ModeGuard(hidden);

    // Releasing a hold over an incomplete tree records no size at all.
    drop(area.hold(&root.id, Mode::Exclusive).unwrap());
    let activity = directory_of(&root).join(BARGE_DIR).join(ACTIVITY_DIR);
    assert_eq!(hold::read_activity_bytes(&activity, &root.id), None);

    let info = area
        .list()
        .unwrap()
        .get(&root.id)
        .cloned()
        .expect("the root is listed");
    assert!(info.bytes >= 16, "the readable part is counted");
    assert!(
        info.bytes_approximate,
        "the unreadable part is not called exact"
    );

    // A prune that measures it reports the same, and still caches nothing.
    let report = barge.prune("disk", true).unwrap();
    let measured = report
        .evicted
        .iter()
        .find(|evicted| evicted.id == root.id)
        .expect("the soft cap plans this root");
    assert!(
        measured.bytes_approximate,
        "a lower bound stays approximate"
    );
    assert_eq!(hold::read_activity_bytes(&activity, &root.id), None);
}

#[test]
fn an_incomplete_release_forgets_an_earlier_cached_size() {
    if crate::os::running_as_root() {
        return; // Root reads a 0o000 folder, so the mode denies nothing.
    }
    use std::os::unix::fs::PermissionsExt;
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge
        .area(AreaSpec::new("test", "roots", "disk").soft_cap_bytes(Some(1)))
        .unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("small.bin"), vec![b'x'; 8]).unwrap();
    let activity = directory_of(&root).join(BARGE_DIR).join(ACTIVITY_DIR);

    // A complete release caches the size it measured.
    drop(area.hold(&root.id, Mode::Exclusive).unwrap());
    let cached = hold::read_activity_bytes(&activity, &root.id).expect("a complete size is cached");
    assert!(cached >= 8, "cached: {cached}");

    // More data arrives and this release cannot see all of it, so the old
    // number is forgotten instead of being read back as exact.
    let hidden = root.path.join("hidden");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("unread.bin"), vec![b'x'; 64]).unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = ModeGuard(hidden);
    drop(area.hold(&root.id, Mode::Exclusive).unwrap());

    assert_eq!(hold::read_activity_bytes(&activity, &root.id), None);
    let info = area
        .list()
        .unwrap()
        .get(&root.id)
        .cloned()
        .expect("the root is listed");
    assert!(info.bytes >= 8, "the readable part is measured");
    assert!(info.bytes_approximate, "the stale size is not reused");

    let report = barge.prune("disk", true).unwrap();
    let planned = report
        .evicted
        .iter()
        .find(|evicted| evicted.id == root.id)
        .expect("the soft cap plans this root");
    assert!(
        planned.bytes_approximate,
        "prune measures instead of reusing an old number"
    );
}

#[test]
fn prune_lists_each_area_once_instead_of_reading_it_per_eviction() {
    // A reserve no measured root reaches keeps every root a candidate, so all
    // three evictions still come from one listing.
    let (_temp, barge) = fixture_with_space(0, 1_000_000);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    for _ in 0..3 {
        let root = area.create_root("slot").unwrap();
        fs::write(root.path.join("data"), b"payload larger than the reserve").unwrap();
    }
    reset_list_calls();

    let report = barge.prune("disk", false).unwrap();

    assert_eq!(report.evicted.len(), 3);
    assert_eq!(
        list_calls(),
        1,
        "the reserve pass lists once; each eviction uses the entry it has"
    );
}

#[test]
fn status_uses_recorded_sizes_instead_of_walking_every_root() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    fs::write(root.path.join("data"), b"known size").unwrap();
    drop(area.hold(&root.id, Mode::Exclusive).unwrap());
    let activity = directory_of(&root).join(BARGE_DIR).join(ACTIVITY_DIR);
    let recorded = hold::read_activity_bytes(&activity, &root.id).expect("a recorded size");

    crate::root::reset_tree_bytes_calls();
    let unknown = area.create_root("unmeasured").unwrap();
    fs::write(unknown.path.join("data"), b"unmeasured").unwrap();
    let status = barge.status().unwrap();
    let status = &status[0].areas[0];

    assert_eq!(
        crate::root::tree_bytes_calls(),
        0,
        "no root tree was walked"
    );
    assert_eq!(status.roots, 2);
    assert_eq!(status.bytes, recorded);
    assert!(status.bytes_approximate);
    assert_eq!(status.unmeasured_roots, 1);

    let measured = area.status_with_sizes().unwrap();
    assert_eq!(
        crate::root::tree_bytes_calls(),
        1,
        "only the unrecorded root was walked"
    );
    assert_eq!(measured.roots, 2);
    assert!(measured.bytes > recorded);
    assert_eq!(measured.unmeasured_roots, 0);
    assert!(!measured.bytes_approximate);
    assert_eq!(hold::read_activity_bytes(&activity, &unknown.id), None);
}

#[test]
fn a_soft_cap_dry_run_measures_each_root_once() {
    let (_temp, barge) = fixture_with_space(10, 1);
    let area = barge
        .area(AreaSpec::new("test", "roots", "disk").soft_cap_bytes(Some(1)))
        .unwrap();
    for _ in 0..2 {
        let root = area.create_root("slot").unwrap();
        fs::write(root.path.join("data"), vec![b'x'; 16]).unwrap();
    }
    crate::root::reset_tree_bytes_calls();

    let report = barge.prune("disk", true).unwrap();

    assert_eq!(report.evicted.len(), 2);
    assert_eq!(
        crate::root::tree_bytes_calls(),
        2,
        "each root is measured once and the plan reuses that size"
    );
    assert_eq!(
        report.free_after_bytes,
        report.free_before_bytes + report.freed_bytes,
        "a dry run reports the space the plan would leave"
    );
}

/// Restores a folder's mode so the fixture can still be removed.
struct ModeGuard(PathBuf);

impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn an_unreadable_pin_is_never_read_as_unpinned() {
    if crate::os::running_as_root() {
        return; // Root reads a 0o000 folder, so the mode denies nothing.
    }
    use std::os::unix::fs::PermissionsExt;
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    area.pin(&root.id, "selected output").unwrap();
    let pins = directory_of(&root).join(BARGE_DIR).join(PINS_DIR);
    fs::set_permissions(&pins, fs::Permissions::from_mode(0o000)).unwrap();
    let _guard = ModeGuard(pins);

    let listing = area.list_without_bytes().unwrap();
    assert!(
        listing.get(&root.id).unwrap().pinned,
        "a pin that cannot be read still protects the root"
    );
    let error = area.evict(&root.id).unwrap_err();

    assert_eq!(error.kind(), crate::error::ErrorKind::Io);
    assert!(root.path.is_dir(), "the root was not evicted");
}

#[test]
fn hold_can_start_while_evicted_tree_is_being_deleted() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let doomed = area.create_root("old").unwrap();
    let survivor = area.create_root("new").unwrap();
    let other = area.clone();
    crate::trash::DELETE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let _hold = other
                .try_hold(&survivor.id, Mode::Exclusive)
                .unwrap()
                .unwrap();
        }))
    });
    area.evict(&doomed.id).unwrap();
}

#[test]
fn hold_lock_does_not_follow_a_symlink() {
    use std::os::unix::fs::symlink;
    let (temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let lock = hold_lock_path(root.path.parent().unwrap(), &root.id);
    let victim = temp.child("victim");
    fs::write(&victim, b"safe").unwrap();
    symlink(&victim, &lock).unwrap();
    assert!(area.try_hold(&root.id, Mode::Exclusive).is_err());
    assert_eq!(fs::read(victim).unwrap(), b"safe");
}

#[test]
fn adoption_rechecks_permissions_under_lock() {
    use std::os::unix::fs::PermissionsExt;
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let dir = area.location().unwrap().path().unwrap().join("adopted");
    fs::create_dir_all(&dir).unwrap();
    let changed = dir.clone();
    ADOPT_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            fs::set_permissions(changed, fs::Permissions::from_mode(0o777)).unwrap()
        }))
    });
    assert!(area.adopt_root("adopted", "slot", "id").is_err());
}

#[test]
fn eviction_retries_a_transient_lock_probe_but_respects_a_holder() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let lock_path = hold_lock_path(root.path.parent().unwrap(), &root.id);
    let probe = crate::os::open_lock(&lock_path, "cannot open test lock").unwrap();
    assert!(crate::os::flock(&probe, Mode::Exclusive, false).unwrap());
    // A LockHold, so the hook's drop below unlocks explicitly: a forked
    // child's copy of a raw descriptor would otherwise keep the probe lock
    // held past the drop and refuse the retrying eviction.
    let probe = Rc::new(RefCell::new(Some(crate::os::LockHold::new(probe))));
    let release = probe.clone();
    EVICT_PROBE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            drop(release.borrow_mut().take());
        }))
    });
    area.evict(&root.id).unwrap();
    assert!(probe.borrow().is_none());
    assert!(!root.path.exists());

    let held_root = area.create_root("held").unwrap();
    let hold = area.hold(&held_root.id, Mode::Exclusive).unwrap();
    assert!(area
        .evict(&held_root.id)
        .unwrap_err()
        .message()
        .contains("held"));
    assert!(held_root.path.exists());
    drop(hold);
}

#[test]
fn a_hold_lands_only_after_failed_attempts_while_a_spawn_lets_go_of_the_lock() {
    use std::cell::Cell;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::mpsc;

    // The paused fork inherits every open lock. Give it a test process of its
    // own so it cannot keep locks from concurrent fixtures alive.
    const CHILD: &str = "BARGE_TEST_HOLD_FORK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "area::tests::a_hold_lands_only_after_failed_attempts_while_a_spawn_lets_go_of_the_lock",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated hold fixture failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let fence = Rc::new(RefCell::new(Some(
        area.try_hold(&root.id, Mode::Exclusive)
            .unwrap()
            .expect("the root is free to fence"),
    )));

    // Another thread's spawn forks while the fence is open. The child keeps a
    // copy of the lock descriptor until it execs, and it blocks on `go` until
    // the test releases it.
    let (mut forked, forked_writer) = std::io::pipe().unwrap();
    let (go_reader, go) = std::io::pipe().unwrap();
    let (spawned_tx, spawned_rx) = mpsc::channel();
    let spawner = std::thread::spawn(move || {
        let mut command = std::process::Command::new("true");
        // SAFETY: the hook calls only `write` and `read` on descriptors it owns,
        // with pointers to one-byte arrays that live across each call. Both are
        // async-signal-safe, and the hook allocates nothing.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(move || {
                let reported = *b"f";
                libc::write(forked_writer.as_raw_fd(), reported.as_ptr().cast(), 1);
                let mut released = [0u8];
                libc::read(go_reader.as_raw_fd(), released.as_mut_ptr().cast(), 1);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let _ = spawned_tx.send(());
        child.wait().unwrap()
    });
    let mut reported = [0u8];
    forked.read_exact(&mut reported).unwrap();

    // Each attempt opens the lock file, and the open hook runs once per
    // attempt before its lock is tried. The first two attempts run while the
    // fence holder still holds the lock (a dropped non-inheritable hold would
    // release it despite the child's inherited copy, so the fence stays alive
    // until the third attempt). The third releases the child, waits for the
    // spawn, and drops the fence, so only the third attempt can land.
    // try_hold counts its attempts rather than timing them, so this sequence
    // does not depend on how long the test thread is descheduled.
    let attempts = Rc::new(Cell::new(0));
    let release = Rc::new(RefCell::new(Some((go, spawned_rx))));
    for attempt in (1..=3).rev() {
        let attempts = attempts.clone();
        let release = release.clone();
        let fence = fence.clone();
        push_lock_open_hook(move || {
            attempts.set(attempts.get() + 1);
            if attempt == 3 {
                if let Some((mut go, spawned)) = release.borrow_mut().take() {
                    go.write_all(b"g").unwrap();
                    spawned.recv().unwrap();
                }
                drop(fence.borrow_mut().take());
            }
        });
    }

    let hold = area.try_hold(&root.id, Mode::Exclusive).unwrap();
    let attempts_made = attempts.get();
    // If no attempt released the child, release it now so the spawn finishes
    // and the failure below is reported rather than hung on. Write a byte rather
    // than close the pipe: the child holds its own copy of the write end, so
    // closing ours would never end its read.
    if let Some((mut go, _spawned)) = release.borrow_mut().take() {
        let _ = go.write_all(b"g");
    }
    assert!(spawner.join().unwrap().success());
    assert!(hold.is_some(), "the hold must land once the spawn lets go");
    assert!(
        attempts_made >= 3,
        "the hold must land on a retry after two failed attempts, not before: {attempts_made}"
    );
}

#[test]
fn many_holds_flush_sizes_but_not_acquisition_timestamps() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    crate::state::SYNC_COUNTS.with(|counts| counts.set((0, 0)));
    let roots: Vec<_> = (0..256)
        .map(|_| area.create_root("slot").unwrap())
        .collect();
    // Each root's marker and sibling ownership file each remain durable:
    // one file sync and one folder sync apiece, per root.
    assert_eq!(crate::state::SYNC_COUNTS.with(Cell::get), (512, 512));
    crate::state::SYNC_COUNTS.with(|counts| counts.set((0, 0)));
    let holds: Vec<_> = roots
        .iter()
        .map(|root| area.try_hold(&root.id, Mode::Exclusive).unwrap().unwrap())
        .collect();
    assert_eq!(crate::state::SYNC_COUNTS.with(Cell::get), (0, 0));
    drop(holds);
    assert_eq!(crate::state::SYNC_COUNTS.with(Cell::get), (256, 256));
}

#[test]
fn clearing_a_cached_size_is_durable() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let root = area.create_root("slot").unwrap();
    let activity = root
        .path
        .parent()
        .unwrap()
        .join(BARGE_DIR)
        .join(ACTIVITY_DIR);
    hold::record_activity(&activity, &root.id, 1, hold::RecordedSize::Exact(42)).unwrap();
    crate::state::SYNC_COUNTS.with(|counts| counts.set((0, 0)));
    hold::record_activity(&activity, &root.id, 2, hold::RecordedSize::Unchanged).unwrap();
    assert_eq!(crate::state::SYNC_COUNTS.with(Cell::get), (0, 0));
    assert_eq!(hold::read_activity_bytes(&activity, &root.id), Some(42));
    hold::record_activity(&activity, &root.id, 3, hold::RecordedSize::Unknown).unwrap();
    assert_eq!(crate::state::SYNC_COUNTS.with(Cell::get), (1, 1));
    assert_eq!(hold::read_activity_bytes(&activity, &root.id), None);
}

/// The hidden creating siblings currently inside `directory`, sorted.
fn creating_siblings(directory: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(directory)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| root::creating_id(&path.file_name().unwrap().to_string_lossy()).is_some())
        .collect();
    found.sort();
    found
}

/// Create the final folder the in-flight root is about to publish onto, as a
/// racing writer that took the name first would. Returns that folder.
fn occupy_final_name(directory: &Path) -> PathBuf {
    let sibling = creating_siblings(directory)
        .into_iter()
        .next()
        .expect("the creating sibling exists");
    let MarkerRead::Valid(marker) = root::read_marker(&sibling) else {
        panic!("the marker is written before publication");
    };
    let occupied = directory.join(root::derived_folder(&marker.label, &marker.id));
    fs::create_dir(&occupied).unwrap();
    occupied
}

/// Occupy the final name on every publish attempt, as hooks are one-shot.
fn install_occupy_hook(directory: PathBuf) {
    CREATE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            occupy_final_name(&directory);
            install_occupy_hook(directory);
        }));
    });
}

#[test]
fn a_crash_after_the_marker_before_publish_leaves_no_visible_root() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    CREATE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| panic!("simulated crash")));
    });
    let crashed_area = area.clone();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = crashed_area.create_root("slot");
    }));
    assert!(crashed.is_err(), "the simulated crash stops creation");

    // The marker exists, but only inside the hidden sibling: nothing is
    // visible under a final root name, and listing ignores the sibling.
    let siblings = creating_siblings(&directory);
    assert_eq!(siblings.len(), 1);
    let MarkerRead::Valid(marker) = root::read_marker(&siblings[0]) else {
        panic!("the crash left a readable marker in the sibling");
    };
    assert!(!directory
        .join(root::derived_folder(&marker.label, &marker.id))
        .exists());
    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert!(listing.stragglers.is_empty(), "{listing:?}");
}

#[test]
fn a_crash_before_the_marker_leaves_only_an_empty_sibling() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    CREATE_BEFORE_MARKER_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| panic!("simulated crash")));
    });
    let crashed_area = area.clone();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = crashed_area.create_root("slot");
    }));
    assert!(crashed.is_err(), "the simulated crash stops creation");

    // The sibling exists and holds its ownership file — written as its
    // first content — but no marker. The ownership file proves Barge
    // made it, so listing suppresses it exactly like the post-marker
    // leftover: never a root, never a straggler.
    let siblings = creating_siblings(&directory);
    assert_eq!(siblings.len(), 1);
    let entries: Vec<String> = fs::read_dir(&siblings[0])
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, [root::CREATING_NAME], "no marker was published");
    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert!(listing.stragglers.is_empty(), "{listing:?}");
}

#[test]
fn a_crash_before_the_ownership_rename_still_proves_the_sibling_by_its_complete_temporary() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    // Stop the ownership publish after its temporary file is completely
    // written and synced, before it is renamed into place.
    crate::state::set_before_rename(Some(Box::new(|| panic!("simulated crash"))));
    let crashed_area = area.clone();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = crashed_area.create_root("slot");
    }));
    assert!(crashed.is_err(), "the simulated crash stops creation");

    // Only the temporary remains: no ownership file at its final name, no
    // marker. Its complete content is the proof, so listing suppresses
    // the sibling exactly like a renamed ownership file would.
    let siblings = creating_siblings(&directory);
    assert_eq!(siblings.len(), 1);
    let temporary = siblings[0]
        .read_dir()
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    assert_eq!(temporary.len(), 1, "{temporary:?}");
    let temporary_name = temporary[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        temporary_name.starts_with("..barge-creating.json.") && temporary_name.ends_with(".tmp"),
        "{temporary_name}"
    );
    assert!(!siblings[0].join(root::CREATING_NAME).exists());
    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert!(listing.stragglers.is_empty(), "{listing:?}");

    // An incomplete temporary proves nothing by its name: truncated to a
    // partial record, the same sibling is reported as a straggler.
    fs::write(&temporary[0], b"{\"schema\":\"barge.creating/1\"").unwrap();
    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert_eq!(listing.stragglers.len(), 1, "{listing:?}");
    assert_eq!(listing.stragglers[0].path, siblings[0]);
}

#[test]
fn special_files_at_proof_names_neither_block_nor_prove() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    let mkfifo = |path: &Path| {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo runs");
        assert!(status.success());
    };

    // A FIFO at the ownership file name: reading it must not block, and
    // it proves nothing.
    let fifo_final = directory.join(".barge-creating-aaaaaaaaaaaaaaaa");
    fs::create_dir(&fifo_final).unwrap();
    mkfifo(&fifo_final.join(root::CREATING_NAME));

    // A FIFO at an ownership temporary name.
    let fifo_temp = directory.join(".barge-creating-bbbbbbbbbbbbbbbb");
    fs::create_dir(&fifo_temp).unwrap();
    mkfifo(&fifo_temp.join("..barge-creating.json.4242.1.tmp"));

    // A symlink at the ownership name pointing at a complete, valid
    // ownership record elsewhere: following it would prove the folder,
    // so the read must refuse to follow.
    let linked = directory.join(".barge-creating-cccccccccccccccc");
    fs::create_dir(&linked).unwrap();
    let target = directory.join("elsewhere.json");
    fs::write(
        &target,
        br#"{"schema":"barge.creating/1","area":"test/roots","id":"cccccccccccccccc","created_unix_ms":1}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(&target, linked.join(root::CREATING_NAME)).unwrap();

    // A symlink at a temporary name, likewise refused.
    let linked_temp = directory.join(".barge-creating-dddddddddddddddd");
    fs::create_dir(&linked_temp).unwrap();
    let target2 = directory.join("elsewhere2.json");
    fs::write(
        &target2,
        br#"{"schema":"barge.creating/1","area":"test/roots","id":"dddddddddddddddd","created_unix_ms":1}"#,
    )
    .unwrap();
    std::os::unix::fs::symlink(
        &target2,
        linked_temp.join("..barge-creating.json.4242.1.tmp"),
    )
    .unwrap();

    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert_eq!(listing.stragglers.len(), 4, "{listing:?}");
    for sibling in [&fifo_final, &fifo_temp, &linked, &linked_temp] {
        assert!(
            listing.stragglers.iter().any(|s| &s.path == sibling),
            "{} reported unproven",
            sibling.display()
        );
    }
}

#[test]
fn unknown_creating_prefix_entries_are_reported_as_stragglers() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    // A foreign folder that merely starts with the prefix.
    let foreign = directory.join(".barge-creating-backup");
    fs::create_dir(&foreign).unwrap();
    // A damaged sibling: unreadable marker next to unrelated contents.
    let damaged = directory.join(".barge-creating-0123456789abcdef");
    fs::create_dir(&damaged).unwrap();
    fs::write(damaged.join(root::MARKER_NAME), b"not a marker").unwrap();
    fs::write(damaged.join("notes.txt"), b"mine").unwrap();

    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert_eq!(listing.stragglers.len(), 2, "{listing:?}");
    assert!(listing
        .stragglers
        .iter()
        .any(|s| s.path == foreign && s.reason.contains("not a recognized Barge root")));
    assert!(listing
        .stragglers
        .iter()
        .any(|s| s.path == damaged && s.reason.contains("cannot parse")));
}

#[test]
fn an_adopted_root_may_use_the_creating_prefix_as_its_folder_name() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(directory.join(".barge-creating-foo")).unwrap();

    // A caller-chosen folder with the creating prefix, adopted before or
    // after atomic creation existed, is a published root: its recorded
    // folder distinguishes it from a half-created sibling.
    let root = area
        .adopt_root(".barge-creating-foo", "slot", "adopted-1")
        .unwrap();
    let listing = area.list_without_bytes().unwrap();
    assert_eq!(listing.roots.len(), 1, "{listing:?}");
    assert_eq!(listing.roots[0].id, root.id);
    assert_eq!(listing.roots[0].path, root.path);
    assert!(listing.stragglers.is_empty(), "{listing:?}");
    assert_eq!(area.resolve("adopted-1").unwrap().path, root.path);

    // Duplicate-ID checks see it too, so a second root cannot take its ID.
    fs::create_dir(directory.join("other")).unwrap();
    let error = area.adopt_root("other", "slot", "adopted-1").unwrap_err();
    assert_eq!(error.kind(), crate::error::ErrorKind::Refused);
    assert!(error.message().contains("already used"), "{error}");
}

#[test]
fn a_pre_existing_sibling_is_never_claimed_as_ours() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    // A foreign folder already occupies the sibling name this creation
    // would mint, holding only a file whose name resembles a marker
    // temporary. Creation must discover the collision at `create_dir` —
    // before writing anything — and leave the occupant exactly as found.
    let id = "0123456789abcdef";
    let foreign = directory.join(root::creating_folder(id));
    fs::create_dir(&foreign).unwrap();
    let notes = foreign.join("..barge-root.json.notes.tmp");
    fs::write(&notes, b"the caller's own notes").unwrap();
    let marker = RootMarker {
        schema: root::ROOT_SCHEMA.to_string(),
        area: area.key().label(),
        id: id.to_string(),
        label: "slot".to_string(),
        created_unix_ms: 1,
        expires_unix_ms: None,
        folder: None,
        extra: crate::Extra::new(),
    };
    let final_path = directory.join(format!("slot-{id}"));
    let outcome = publish_new_root(&directory, &final_path, id, &marker).unwrap();
    assert!(
        matches!(outcome, RootPublish::Occupied(_)),
        "the occupied sibling is refused, not claimed"
    );
    assert_eq!(fs::read(&notes).unwrap(), b"the caller's own notes");
    assert!(
        !foreign.join(root::CREATING_NAME).exists(),
        "no ownership file was written into a folder Barge did not make"
    );
    assert!(!final_path.exists());
    // And it stays reported, never suppressed as a leftover.
    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert_eq!(listing.stragglers.len(), 1, "{listing:?}");
    assert_eq!(listing.stragglers[0].path, foreign);
}

#[test]
fn a_taken_final_name_is_not_clobbered_and_creation_retries() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    let occupied = Rc::new(RefCell::new(None));
    let hook_occupied = occupied.clone();
    let hook_directory = directory.clone();
    CREATE_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            *hook_occupied.borrow_mut() = Some(occupy_final_name(&hook_directory));
        }));
    });

    let root = area.create_root("slot").unwrap();

    let occupied = occupied.borrow().clone().expect("the hook ran");
    assert_ne!(root.path, occupied);
    assert!(occupied.is_dir(), "the occupant stays");
    assert!(
        fs::read_dir(&occupied).unwrap().next().is_none(),
        "nothing was published into the occupant"
    );
    assert!(!occupied.join(root::MARKER_NAME).exists());
    assert!(creating_siblings(&directory).is_empty());
    let published: Vec<String> = fs::read_dir(&root.path)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        published,
        [root::MARKER_NAME],
        "the ownership file is removed once the marker exists"
    );
    assert_eq!(area.list_without_bytes().unwrap().roots.len(), 1);
}

#[test]
fn creation_gives_up_after_three_taken_final_names_without_touching_them() {
    let (_temp, barge) = fixture();
    let area = barge.area(AreaSpec::new("test", "roots", "disk")).unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();
    install_occupy_hook(directory.clone());

    let error = area.create_root("slot").unwrap_err();

    assert!(error.message().contains("cannot create a root"), "{error}");
    assert!(creating_siblings(&directory).is_empty());
    let occupants: Vec<PathBuf> = fs::read_dir(&directory)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("slot-")
        })
        .collect();
    assert_eq!(occupants.len(), 3, "{occupants:?}");
    for occupant in occupants {
        assert!(
            fs::read_dir(&occupant).unwrap().next().is_none(),
            "{} was not clobbered",
            occupant.display()
        );
    }
}
