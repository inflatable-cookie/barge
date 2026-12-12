//! Root markers: the live root keeps its `.barge-root.json` through the sweeps
//! that run against its area, and a folder a caller makes by hand inside a
//! scratch area is a straggler, never a root.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::{self, FileTimes};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use barge::testing::TempDir;
use barge::{
    Absent, AreaSpec, Barge, Class, FakeOs, MaintainConfig, MaintainOptions, ManualClock,
    Placement, StragglerAction, StragglerMode, VolumeRegistration,
};

const GIB: u64 = 1 << 30;
const VOLUME_UUID: &str = "11111111-2222-3333-4444-555555555555";
const NOW_MS: u64 = 10_000_000_000;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const MARKER: &str = ".barge-root.json";

struct Setup {
    _temp: TempDir,
    mount: PathBuf,
    barge: Barge,
    clock: Arc<ManualClock>,
}

fn setup(name: &str) -> Setup {
    let temp = TempDir::new(name).unwrap();
    let mount = temp.folder("stash").unwrap();
    let state = temp.folder("state").unwrap();
    let os = Arc::new(FakeOs::with_volume(&mount, VOLUME_UUID, 50 * GIB));
    let clock = Arc::new(ManualClock::new(NOW_MS));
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
    Setup {
        _temp: temp,
        mount,
        barge,
        clock,
    }
}

fn set_mtime(path: &Path, unix_ms: u64) {
    let when = UNIX_EPOCH + Duration::from_millis(unix_ms);
    fs::File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(when))
        .unwrap();
}

/// Set every entry of a caller's folder to one age, so no file in it is fresh.
fn age_tree(folder: &Path, unix_ms: u64) {
    for entry in [
        folder.to_path_buf(),
        folder.join("tmp"),
        folder.join("tmp/log.txt"),
        folder.join(".nucleus-test-temp-root"),
    ] {
        set_mtime(&entry, unix_ms);
    }
}

fn delete_mode(grace_s: u64) -> MaintainConfig {
    MaintainConfig {
        schema: None,
        budget_s: None,
        straggler_mode: StragglerMode::Delete,
        straggler_grace_s: grace_s,
        straggler_exclude: vec![],
    }
}

#[test]
fn live_roots_keep_their_markers_through_expiry_eviction_and_straggler_sweeps() {
    let setup = setup("root-markers-live");
    let scratch = setup.barge.scratch("Stash", "barge").unwrap();
    let live = scratch
        .create("live", Duration::from_secs(3 * 24 * 3600))
        .unwrap();
    let short = scratch.create("short", Duration::from_secs(3600)).unwrap();
    setup.clock.advance(2 * 3600 * 1000);

    // Report mode still evicts an expired root; the live root keeps its marker.
    setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(!short.path.exists());
    assert!(live.path.join(MARKER).is_file());

    scratch.area().sweep_trash().unwrap();
    assert!(live.path.join(MARKER).is_file());
    let listing = scratch.roots().unwrap();
    assert_eq!(listing.roots.len(), 1);
    assert!(listing.stragglers.is_empty());

    // Delete mode with the straggler sweep on must leave the live root alone.
    setup
        .barge
        .set_maintain_config(&delete_mode(7 * DAY_MS / 1000))
        .unwrap();
    setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(live.path.join(MARKER).is_file());
    assert_eq!(scratch.roots().unwrap().roots.len(), 1);
}

#[test]
fn a_folder_made_by_hand_in_a_scratch_area_is_a_straggler_and_never_a_root() {
    let setup = setup("root-markers-hand-made");
    let scratch = setup.barge.scratch("Stash", "barge").unwrap();
    let live = scratch
        .create("live", Duration::from_secs(3 * 24 * 3600))
        .unwrap();

    // A caller recreating a root with mkdir: its own marker and a tmp leaf, no Barge marker.
    let by_hand = setup
        .mount
        .join("scratch/barge/19f99a966020-c465287ff6063b11");
    fs::create_dir_all(by_hand.join("tmp")).unwrap();
    fs::write(
        by_hand.join(".nucleus-test-temp-root"),
        b"{\"token\":\"t\"}",
    )
    .unwrap();
    fs::write(by_hand.join("tmp/log.txt"), b"log").unwrap();
    let eight_days_ago = NOW_MS - 8 * DAY_MS;
    age_tree(&by_hand, eight_days_ago);

    let listing = scratch.roots().unwrap();
    assert_eq!(listing.roots.len(), 1);
    assert_eq!(listing.roots[0].id, live.id);
    assert_eq!(listing.stragglers.len(), 1);
    assert_eq!(listing.stragglers[0].path, by_hand);
    assert!(listing.stragglers[0]
        .reason
        .starts_with("no .barge-root.json"));
    assert!(listing.stragglers[0]
        .reason
        .contains("not a recognized Barge root"));

    // Report mode keeps it and names it as a candidate.
    let report = setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(by_hand.join("tmp/log.txt").exists());
    assert!(report
        .stragglers
        .iter()
        .all(|s| s.action == StragglerAction::Reported));

    // Delete mode takes it once it is past grace, and only then.
    setup
        .barge
        .set_maintain_config(&delete_mode(7 * DAY_MS / 1000))
        .unwrap();
    age_tree(&by_hand, NOW_MS - DAY_MS);
    setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(
        by_hand.exists(),
        "a folder touched a day ago is inside grace"
    );
    assert!(live.path.join(MARKER).is_file());

    age_tree(&by_hand, eight_days_ago);
    let swept = setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(swept
        .stragglers
        .iter()
        .any(|s| s.path == by_hand && s.action == StragglerAction::Deleted));
    assert!(!by_hand.exists());
    assert!(live.path.join(MARKER).is_file());
    assert_eq!(scratch.roots().unwrap().roots.len(), 1);
}

#[test]
fn doctor_names_folders_made_by_hand_without_counting_them_as_drift() {
    let setup = setup("root-markers-doctor");
    let scratch = setup.barge.scratch("Stash", "barge").unwrap();
    let live = scratch
        .create("live", Duration::from_secs(3 * 24 * 3600))
        .unwrap();
    let by_hand = setup
        .mount
        .join("scratch/barge/19f99a966020-c465287ff6063b11");
    fs::create_dir_all(&by_hand).unwrap();

    let report = setup.barge.doctor().unwrap();
    assert!(report.ok, "a straggler is reported, not drift: {report:?}");
    assert_eq!(report.straggler_areas.len(), 1);
    let area = &report.straggler_areas[0];
    assert!(area.area.ends_with("/barge"), "{}", area.area);
    assert_eq!(area.count, 1);
    assert_eq!(area.examples.len(), 1);
    assert_eq!(area.examples[0].path, by_hand);
    assert!(area.examples[0]
        .reason
        .contains("not a recognized Barge root"));
    assert!(live.path.join(MARKER).is_file());

    fs::remove_dir(&by_hand).unwrap();
    assert!(setup.barge.doctor().unwrap().straggler_areas.is_empty());
}

#[test]
fn a_half_created_root_is_ignored_by_listing_and_reaped_by_maintain_after_grace() {
    let setup = setup("root-markers-creating");
    let scratch = setup.barge.scratch("Stash", "barge").unwrap();
    let live = scratch
        .create("live", Duration::from_secs(3 * 24 * 3600))
        .unwrap();
    let half = scratch
        .create("half", Duration::from_secs(3 * 24 * 3600))
        .unwrap();

    // A crash after the marker but before publication leaves the root in its
    // hidden creating sibling, under no final name.
    let leftover = half
        .path
        .parent()
        .unwrap()
        .join(format!(".barge-creating-{}", half.id));
    fs::rename(&half.path, &leftover).unwrap();
    assert!(leftover.join(MARKER).is_file());

    // Listing and doctor ignore it entirely: not a root, not a straggler.
    let listing = scratch.roots().unwrap();
    assert_eq!(listing.roots.len(), 1);
    assert_eq!(listing.roots[0].id, live.id);
    assert!(listing.stragglers.is_empty(), "{listing:?}");
    assert!(setup.barge.doctor().unwrap().straggler_areas.is_empty());

    // Inside grace maintain keeps it; past grace it reaps it like a straggler.
    setup
        .barge
        .set_maintain_config(&delete_mode(7 * DAY_MS / 1000))
        .unwrap();
    for entry in [&leftover, &leftover.join(MARKER)] {
        set_mtime(entry, NOW_MS - DAY_MS);
    }
    setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(leftover.exists(), "a leftover inside grace is kept");

    for entry in [&leftover, &leftover.join(MARKER)] {
        set_mtime(entry, NOW_MS - 8 * DAY_MS);
    }
    let swept = setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(
        swept
            .stragglers
            .iter()
            .any(|s| s.path == leftover && s.action == StragglerAction::Deleted),
        "{:?}",
        swept.stragglers
    );
    assert!(!leftover.exists());
    assert!(live.path.join(MARKER).is_file());
    assert_eq!(scratch.roots().unwrap().roots.len(), 1);
}

#[test]
fn markerless_creating_leftovers_are_reaped_by_maintain_after_grace() {
    let setup = setup("root-markers-creating-markerless");
    let scratch = setup.barge.scratch("Stash", "barge").unwrap();
    let live = scratch
        .create("live", Duration::from_secs(3 * 24 * 3600))
        .unwrap();
    let area_dir = live.path.parent().unwrap().to_path_buf();

    // The two pre-marker crash states: an empty sibling, and one holding
    // only the temporary file a marker publish writes beside the marker.
    let empty = area_dir.join(".barge-creating-0123456789abcdef");
    fs::create_dir(&empty).unwrap();
    let temp_only = area_dir.join(".barge-creating-fedcba9876543210");
    fs::create_dir(&temp_only).unwrap();
    let temp_file = temp_only.join("..barge-root.json.4242.7.tmp");
    fs::write(&temp_file, b"{\"schema\":\"barge.root/1\"").unwrap();

    // No marker was ever published, so nothing proves Barge owns these:
    // listing reports them as ordinary stragglers, never as roots.
    let listing = scratch.roots().unwrap();
    assert_eq!(listing.roots.len(), 1, "{listing:?}");
    assert_eq!(listing.roots[0].id, live.id);
    assert_eq!(listing.stragglers.len(), 2, "{listing:?}");
    assert!(listing.stragglers.iter().any(|s| s.path == empty));
    assert!(listing.stragglers.iter().any(|s| s.path == temp_only));

    // Inside the scratch class folder the ordinary straggler grace rule
    // applies to them, exactly as to any foreign folder.
    setup
        .barge
        .set_maintain_config(&delete_mode(7 * DAY_MS / 1000))
        .unwrap();
    for entry in [&empty, &temp_only, &temp_file] {
        set_mtime(entry, NOW_MS - DAY_MS);
    }
    setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(empty.exists() && temp_only.exists(), "inside grace");

    for entry in [&empty, &temp_only, &temp_file] {
        set_mtime(entry, NOW_MS - 8 * DAY_MS);
    }
    let swept = setup.barge.maintain(MaintainOptions::new()).unwrap();
    for leftover in [&empty, &temp_only] {
        assert!(
            swept
                .stragglers
                .iter()
                .any(|s| &s.path == leftover && s.action == StragglerAction::Deleted),
            "{} not reaped: {:?}",
            leftover.display(),
            swept.stragglers
        );
        assert!(!leftover.exists());
    }
    assert!(live.path.join(MARKER).is_file());
    assert_eq!(scratch.roots().unwrap().roots.len(), 1);
}

#[test]
fn a_foreign_creating_folder_in_a_non_scratch_area_is_reported_and_never_deleted() {
    let setup = setup("root-markers-creating-foreign");
    let area = setup
        .barge
        .area(AreaSpec::new("test", "roots", "Stash"))
        .unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();

    // A caller-owned folder whose name and contents merely resemble a
    // crash leftover: a minted-looking suffix and a file whose name looks
    // like a marker temporary. Neither proves Barge created it.
    let foreign = directory.join(".barge-creating-0123456789abcdef");
    fs::create_dir(&foreign).unwrap();
    let notes = foreign.join("..barge-root.json.notes.tmp");
    fs::write(&notes, b"the caller's own notes").unwrap();
    // Even a special file at the ownership name must not block maintain's
    // proof check or count as proof.
    let fifo = foreign.join(".barge-creating.json");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    for entry in [&foreign, &notes] {
        set_mtime(entry, NOW_MS - 8 * DAY_MS);
    }

    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert_eq!(listing.stragglers.len(), 1, "{listing:?}");
    assert_eq!(listing.stragglers[0].path, foreign);

    // Past grace, in delete mode, maintain still leaves it alone outside
    // the scratch class folders: unproven folders are never deleted there.
    setup
        .barge
        .set_maintain_config(&delete_mode(7 * DAY_MS / 1000))
        .unwrap();
    let report = setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(
        !report
            .stragglers
            .iter()
            .any(|s| s.path == foreign && s.action == StragglerAction::Deleted),
        "{:?}",
        report.stragglers
    );
    assert_eq!(fs::read(&notes).unwrap(), b"the caller's own notes");
    assert!(fs::symlink_metadata(&fifo).is_ok(), "the FIFO is untouched");
}

#[test]
fn a_markerless_sibling_with_an_ownership_file_is_reaped_in_a_non_scratch_area() {
    let setup = setup("root-markers-creating-ownership");
    let area = setup
        .barge
        .area(AreaSpec::new("test", "roots", "Stash"))
        .unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    fs::create_dir_all(&directory).unwrap();

    // The pre-marker crash state in a non-scratch area: a sibling holding
    // only the ownership file written as its first content.
    let sibling = directory.join(".barge-creating-0123456789abcdef");
    fs::create_dir(&sibling).unwrap();
    let ownership = sibling.join(".barge-creating.json");
    fs::write(
        &ownership,
        br#"{"schema":"barge.creating/1","area":"test/roots","id":"0123456789abcdef","created_unix_ms":1}"#,
    )
    .unwrap();

    let listing = area.list_without_bytes().unwrap();
    assert!(listing.roots.is_empty(), "{listing:?}");
    assert!(listing.stragglers.is_empty(), "{listing:?}");

    setup
        .barge
        .set_maintain_config(&delete_mode(7 * DAY_MS / 1000))
        .unwrap();
    for entry in [&sibling, &ownership] {
        set_mtime(entry, NOW_MS - DAY_MS);
    }
    setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(sibling.exists(), "inside grace");

    for entry in [&sibling, &ownership] {
        set_mtime(entry, NOW_MS - 8 * DAY_MS);
    }
    let swept = setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(
        swept
            .stragglers
            .iter()
            .any(|s| s.path == sibling && s.action == StragglerAction::Deleted),
        "{:?}",
        swept.stragglers
    );
    assert!(!sibling.exists());
}

#[test]
fn an_interrupted_creating_cleanup_resumes_in_a_non_scratch_area() {
    use std::os::unix::fs::MetadataExt;

    let setup = setup("root-markers-creating-resume");
    let area = setup
        .barge
        .area(AreaSpec::new("test", "roots", "Stash"))
        .unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();
    let root = area.create_root("slot").unwrap();
    // A proven leftover, claimed into a synthetic trash wrapper by a pass
    // that then stopped before deleting it (crash or pause after the move).
    let sibling = directory.join(format!(".barge-creating-{}", root.id));
    fs::rename(&root.path, &sibling).unwrap();
    fs::write(sibling.join("data.bin"), b"payload").unwrap();
    let trash_dir = directory.join(".trash");
    fs::create_dir_all(&trash_dir).unwrap();
    let wrapper = trash_dir.join(".barge-straggler-aaaaaaaaaaaaaaaa");
    fs::create_dir(&wrapper).unwrap();
    let payload = wrapper.join("payload");
    fs::rename(&sibling, &payload).unwrap();
    let identity = fs::symlink_metadata(&payload).unwrap();
    let created = identity
        .created()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap();
    fs::write(
        wrapper.join(MARKER),
        format!(
            concat!(
                "{{\"schema\":\"barge.root/2\",\"area\":\"barge/stragglers\",",
                "\"id\":\"aaaaaaaaaaaaaaaa\",\"label\":\"straggler\",",
                "\"created_unix_ms\":1,\"folder\":\".barge-straggler-aaaaaaaaaaaaaaaa\",",
                "\"payload_dev\":{},\"payload_ino\":{},",
                "\"payload_created_s\":{},\"payload_created_ns\":{}}}"
            ),
            identity.dev(),
            identity.ino(),
            created.as_secs(),
            created.subsec_nanos()
        ),
    )
    .unwrap();

    // The next pass resumes the claim where the interrupted one stopped.
    let report = setup.barge.maintain(MaintainOptions::new()).unwrap();
    assert!(!wrapper.exists(), "resumed claim deleted: {report:?}");
    assert!(report.deleted.iter().any(|d| d.path == wrapper));
}

/// Restores a folder's mode so the fixture can still be removed.
struct ModeGuard(PathBuf);

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn an_area_that_cannot_be_listed_is_unknown_and_the_rest_of_doctor_still_reports() {
    let setup = setup("root-markers-unlistable");
    let scratch = setup.barge.scratch("Stash", "barge").unwrap();
    let live = scratch
        .create("live", Duration::from_secs(3 * 24 * 3600))
        .unwrap();
    let area_dir = setup.mount.join("scratch/barge");
    fs::set_permissions(&area_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = ModeGuard(area_dir.clone());
    if fs::read_dir(&area_dir).is_ok() {
        return; // Running as root: the mode denies nothing, so there is no failure to test.
    }

    let report = setup
        .barge
        .doctor()
        .expect("doctor returns its report when one area cannot be listed");
    assert_eq!(report.volume_reports.len(), 1, "{report:?}");
    assert!(report.volume_reports[0].ok(), "{report:?}");
    assert_eq!(report.unscanned_areas.len(), 1, "{report:?}");
    assert!(report.unscanned_areas[0].area.ends_with("/barge"));
    assert!(!report.unscanned_areas[0].reason.is_empty());
    assert!(report.straggler_areas.is_empty());
    assert!(
        !report.ok,
        "an area that cannot be checked is unknown, not ok"
    );
    assert_eq!(report.problems(), 1);

    drop(_restore);
    assert!(setup.barge.doctor().unwrap().ok);
    assert!(live.path.join(MARKER).is_file());
}
