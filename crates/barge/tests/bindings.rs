//! Binding records, the `link` kind and `barge doctor`, on temporary
//! directories with a fake volume identity. Nothing here touches a real home
//! folder or a real drive.

// An integration test target is its own crate, and its fixture helpers are not
// inside a `#[test]` function, where `clippy.toml` grants the exception. Tests
// may unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use barge::{
    Absent, ApplyOptions, Barge, Binding, BindingState, BindingTarget, Class, EntryIdentity,
    Observed, Placement, Prior, RecordedVolume,
};
use common::{snapshot, Fixture, OTHER_UUID, TIB, UUID};

fn layout(fixture: &Fixture) {
    fixture
        .barge
        .set_layout(
            Class::Caches,
            Placement {
                volume: "Builds".into(),
                path: "caches".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
}

/// A folder inside the caches class, created so the link has a destination.
fn class_folder(fixture: &Fixture, relative: &str) -> PathBuf {
    let path = fixture.base().join("caches").join(relative);
    fs::create_dir_all(&path).unwrap();
    path
}

/// A `vms` class folder, where a tool's disk images live.
fn vms_layout(fixture: &Fixture) -> PathBuf {
    fixture
        .barge
        .set_layout(
            Class::Vms,
            Placement {
                volume: "Builds".into(),
                path: "vms".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
    let folder = fixture.base().join("vms");
    fs::create_dir_all(&folder).unwrap();
    folder
}

/// The device and inode of an entry, as Barge records them.
fn identity(path: &Path) -> EntryIdentity {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::metadata(path).unwrap();
    EntryIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        extra: Default::default(),
    }
}

/// Replace a file with a fresh one at the same path, so its inode changes.
fn replace_file(path: &Path, contents: &[u8]) {
    let fresh = path.with_file_name("fresh-disk");
    fs::write(&fresh, contents).unwrap();
    fs::rename(&fresh, path).unwrap();
}

/// Rewrite the recorded bindings file through `edit`, the way a record reads
/// once its device or volume UUID has changed, or once an older client wrote it.
fn edit_bindings(fixture: &Fixture, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = fixture.barge.state_dir().join("bindings.json");
    let mut document: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut document);
    fs::write(&path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
}

/// The volume a destination on the registered volume is recorded with.
fn registered(uuid: &str) -> RecordedVolume {
    RecordedVolume::Registered {
        uuid: uuid.to_string(),
        extra: Default::default(),
    }
}

/// The volume remounts: the recorded device number no longer matches, while the
/// entry itself is the same one.
fn remount(document: &mut serde_json::Value) {
    let identity = &mut document["bindings"][0]["applied"]["identity"];
    let dev = identity["dev"].as_u64().unwrap();
    identity["dev"] = serde_json::json!(dev + 1);
}

/// A VM disk bound to a link on the registered volume, returned with the disk
/// and the link.
fn bound_disk(fixture: &Fixture) -> (PathBuf, PathBuf) {
    fixture.register();
    let vms = vms_layout(fixture);
    let disk = vms.join("colima/disk");
    fs::create_dir(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    (disk, link)
}

fn home(fixture: &Fixture) -> PathBuf {
    fixture.temp.folder("home").unwrap()
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap()
}

#[test]
fn plan_and_apply_a_new_link() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);

    let bindings = fixture.barge.bindings();
    let plan = bindings.plan(&binding).unwrap();
    assert_eq!(plan.before, Observed::Absent);
    assert!(!plan.replace);
    assert_eq!(
        plan.after,
        Observed::Link {
            destination: canonical(&destination)
        },
        "the plan records the destination the link will hold"
    );
    assert!(!link.exists(), "plan writes nothing");

    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), canonical(&destination));
    assert_eq!(canonical(&link), canonical(&destination));
    assert_eq!(record.consumer, "cargo-registry");
    assert_eq!(record.class, Class::Caches);
    assert_eq!(record.owned_path(), link);
    assert_eq!(record.prior, Prior::absent());
    assert_eq!(record.applied.value, canonical(&destination));
    assert!(record.applied.at_unix_ms > 0);

    let document = fs::read_to_string(fixture.barge.state_dir().join("bindings.json")).unwrap();
    assert!(document.contains("\"schema\": \"barge.bindings/1\""));
    assert_eq!(bindings.list().unwrap(), vec![record.clone()]);

    // A consumer is recorded once; a second apply is refused until undo.
    let again = bindings.plan(&binding).unwrap_err();
    assert!(
        again.message().contains("already bound"),
        "{}",
        again.message()
    );

    bindings.undo("cargo-registry").unwrap();
    assert!(!link.exists(), "undo removes the link it created");
    assert!(bindings.list().unwrap().is_empty());
    assert!(fs::symlink_metadata(&link).is_err());
}

#[test]
fn undo_adopts_a_link_written_as_a_relative_path() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/git");
    let link = home(&fixture).join("git");
    // A tool that wrote its own link leaves the text it chose behind, here a
    // path relative to the link's folder. Adopt keeps that text and records the
    // resolved destination, so undo has to compare the resolved link.
    let relative = Path::new("..").join(destination.strip_prefix(fixture.temp.path()).unwrap());
    symlink(&relative, &link).unwrap();
    assert_eq!(canonical(&link), canonical(&destination));

    let adopt = fixture
        .barge
        .bindings()
        .adopt(&Binding::link("cargo-git", Class::Caches, &link))
        .unwrap();
    assert_eq!(
        adopt.prior,
        Prior::Link {
            destination: relative.clone(),
            extra: Default::default(),
        }
    );
    assert_eq!(adopt.applied.value, canonical(&destination));
    assert_ne!(
        fs::read_link(&link).unwrap(),
        adopt.applied.value,
        "the raw text is not the resolved value"
    );

    fixture.barge.bindings().undo("cargo-git").unwrap();

    assert_eq!(
        fs::read_link(&link).unwrap(),
        relative,
        "undo restores the relative link adopt found"
    );
}

#[test]
fn undo_adopts_a_link_through_a_symlinked_folder() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    // A macOS `/var`-style path: the text a tool wrote runs through a folder that
    // is itself a symlink, so it never equals the resolved destination.
    let alias = fixture.temp.path().join("alias");
    symlink(fixture.base(), &alias).unwrap();
    let through_alias = alias.join("caches/cargo/registry");
    let link = home(&fixture).join("registry");
    symlink(&through_alias, &link).unwrap();
    assert_eq!(canonical(&link), canonical(&destination));

    let adopt = fixture
        .barge
        .bindings()
        .adopt(&Binding::link("cargo-registry", Class::Caches, &link))
        .unwrap();
    assert_eq!(
        adopt.prior,
        Prior::Link {
            destination: through_alias.clone(),
            extra: Default::default(),
        }
    );
    assert_eq!(adopt.applied.value, canonical(&destination));

    fixture.barge.bindings().undo("cargo-registry").unwrap();

    assert_eq!(
        fs::read_link(&link).unwrap(),
        through_alias,
        "undo restores the link adopt found"
    );
}

#[test]
fn adopt_records_an_existing_link_without_changing_it() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/git");
    let link = home(&fixture).join("git");
    symlink(&destination, &link).unwrap();
    let before = fs::read_link(&link).unwrap();

    let record = fixture
        .barge
        .bindings()
        .adopt(&Binding::link("cargo-git", Class::Caches, &link))
        .unwrap();
    assert_eq!(
        fs::read_link(&link).unwrap(),
        before,
        "adopt changes nothing"
    );
    assert_eq!(
        record.prior,
        Prior::Link {
            destination: before.clone(),
            extra: Default::default(),
        }
    );
    assert_eq!(record.applied.value, canonical(&destination));

    // Undo restores the link it found, byte for byte.
    fixture.barge.bindings().undo("cargo-git").unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), before);

    // Adopt refuses a link that leaves the class folder, and a target that is
    // not a link.
    let outside = fixture.temp.folder("outside").unwrap();
    let stray = home(&fixture).join("stray");
    symlink(&outside, &stray).unwrap();
    let refused = fixture
        .barge
        .bindings()
        .adopt(&Binding::link("stray", Class::Caches, &stray))
        .unwrap_err();
    assert!(
        refused.message().contains("outside"),
        "{}",
        refused.message()
    );
    let refused = fixture
        .barge
        .bindings()
        .adopt(&Binding::link(
            "missing",
            Class::Caches,
            home(&fixture).join("nothing"),
        ))
        .unwrap_err();
    assert!(
        refused.message().contains("no symlink"),
        "{}",
        refused.message()
    );
}

#[test]
fn undo_restores_an_old_link() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let old = fixture.temp.folder("old-place").unwrap();
    let link = home(&fixture).join("registry");
    symlink(&old, &link).unwrap();

    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    assert!(matches!(plan.before, Observed::Link { .. }));
    assert!(!plan.replace, "a symlink is replaced as planned");
    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    assert_eq!(
        record.prior,
        Prior::Link {
            destination: old.clone(),
            extra: Default::default(),
        }
    );
    assert_eq!(canonical(&link), canonical(&destination));

    bindings.undo("cargo-registry").unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), old);
}

#[test]
fn undo_restores_a_preserved_directory() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    fs::create_dir_all(&link).unwrap();
    fs::write(link.join("keep.txt"), b"data").unwrap();

    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    assert!(
        matches!(plan.before, Observed::Directory { .. }),
        "the plan observed the directory that is there"
    );
    assert!(plan.replace, "the plan shows the directory being replaced");

    let refused = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap_err();
    assert!(
        refused.message().contains("replace"),
        "{}",
        refused.message()
    );
    assert!(link.is_dir(), "a refused apply changes nothing");

    bindings
        .apply(&binding, &plan, ApplyOptions { replace: true })
        .unwrap();
    let preserved = link.with_file_name("registry.barge-prior");
    assert_eq!(fs::read_link(&link).unwrap(), destination);
    assert_eq!(fs::read(preserved.join("keep.txt")).unwrap(), b"data");

    bindings.undo("cargo-registry").unwrap();
    assert!(link.is_dir());
    assert_eq!(fs::read(link.join("keep.txt")).unwrap(), b"data");
    assert!(!preserved.exists());
}

#[test]
fn apply_refuses_a_target_that_changed_since_the_plan() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);

    let bindings = fixture.barge.bindings();
    let plan = bindings.plan(&binding).unwrap();
    assert_eq!(plan.before, Observed::Absent);

    // Something appears at the target after the plan was made.
    fs::create_dir(&link).unwrap();
    let refused = bindings
        .apply(&binding, &plan, ApplyOptions { replace: true })
        .unwrap_err();
    assert!(
        refused.message().contains("changed since it was planned"),
        "{}",
        refused.message()
    );
    assert!(link.is_dir(), "a refused apply changes nothing");
    assert!(bindings.list().unwrap().is_empty());
}

#[test]
fn replacing_and_undoing_a_link_never_follows_it() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let first = class_folder(&fixture, "cargo/registry");
    let second = class_folder(&fixture, "cargo/git");
    fs::write(first.join("kept.bin"), b"first").unwrap();
    fs::write(second.join("kept.bin"), b"second").unwrap();
    let link = home(&fixture).join("cargo");
    symlink(&first, &link).unwrap();

    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo", Class::Caches, &link).to(&second);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    assert_eq!(canonical(&link), canonical(&second));
    assert_eq!(
        fs::read(first.join("kept.bin")).unwrap(),
        b"first",
        "replacing a link leaves what it pointed at alone"
    );

    bindings.undo("cargo").unwrap();
    assert_eq!(
        fs::read_link(&link).unwrap(),
        first,
        "undo restores the link that was there"
    );
    assert_eq!(fs::read(first.join("kept.bin")).unwrap(), b"first");
    assert_eq!(fs::read(second.join("kept.bin")).unwrap(), b"second");
}

#[test]
fn apply_refuses_a_value_outside_the_class_folder() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    class_folder(&fixture, "cargo/registry");
    let outside = fixture.temp.folder("outside").unwrap();
    let link = home(&fixture).join("registry");
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&outside);
    let refused = fixture.barge.bindings().plan(&binding).unwrap_err();
    assert!(
        refused
            .message()
            .contains("outside the caches class folder"),
        "{}",
        refused.message()
    );
}

#[test]
fn apply_refuses_a_plan_for_another_destination() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let first = class_folder(&fixture, "cargo/registry");
    let second = class_folder(&fixture, "cargo/git");
    let link = home(&fixture).join("registry");
    let bindings = fixture.barge.bindings();
    let reviewed = Binding::link("cargo-registry", Class::Caches, &link).to(&first);
    let plan = bindings.plan(&reviewed).unwrap();

    let different = Binding::link("cargo-registry", Class::Caches, &link).to(&second);
    let refused = bindings
        .apply(&different, &plan, ApplyOptions::default())
        .unwrap_err();
    assert!(
        refused.message().contains("not the planned"),
        "{}",
        refused.message()
    );
    assert!(fs::symlink_metadata(&link).is_err());
}

#[test]
fn apply_refuses_a_destination_that_now_resolves_elsewhere() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let first = class_folder(&fixture, "cargo/a");
    let second = class_folder(&fixture, "cargo/b");
    let current = fixture.base().join("caches/current");
    symlink(&first, &current).unwrap();
    let link = home(&fixture).join("registry");

    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&current);
    let plan = bindings.plan(&binding).unwrap();
    assert_eq!(
        plan.after,
        Observed::Link {
            destination: canonical(&first)
        },
        "the plan resolves the destination through the symlink"
    );

    // The destination path resolves somewhere else now, although both folders
    // are valid destinations.
    fs::remove_file(&current).unwrap();
    symlink(&second, &current).unwrap();
    let refused = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap_err();
    assert!(
        refused.message().contains("now resolves to"),
        "{}",
        refused.message()
    );
    assert!(fs::symlink_metadata(&link).is_err(), "nothing was linked");
}

#[test]
fn apply_refuses_a_different_real_entry_than_the_plan() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    fs::create_dir(&link).unwrap();

    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    assert!(matches!(plan.before, Observed::Directory { .. }));

    // A different directory of the same shape sits at the target now. Keep the
    // old directory alive under another name so ext4 cannot immediately reuse
    // its freed inode for the replacement.
    let displaced = home(&fixture).join("registry-old");
    fs::rename(&link, &displaced).unwrap();
    fs::create_dir(&link).unwrap();
    let refused = bindings
        .apply(&binding, &plan, ApplyOptions { replace: true })
        .unwrap_err();
    assert!(
        refused.message().contains("changed since it was planned"),
        "{}",
        refused.message()
    );
}

#[test]
fn another_consumer_cannot_own_the_same_target() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let home = home(&fixture);
    let link = home.join("registry");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();

    let other = Binding::link("another", Class::Caches, &link).to(&destination);
    let refused = bindings.plan(&other).unwrap_err();
    assert!(
        refused.message().contains("already recorded for consumer"),
        "{}",
        refused.message()
    );

    // The same target reached through another path is still the same target.
    fs::create_dir(home.join("sub")).unwrap();
    let equivalent =
        Binding::link("another", Class::Caches, home.join("sub/../registry")).to(&destination);
    let refused = bindings.plan(&equivalent).unwrap_err();
    assert!(
        refused.message().contains("already recorded for consumer"),
        "{}",
        refused.message()
    );

    // Adopt refuses a target another consumer already owns.
    let second = home.join("second");
    symlink(&destination, &second).unwrap();
    bindings
        .adopt(&Binding::link("first", Class::Caches, &second))
        .unwrap();
    let refused = bindings
        .adopt(&Binding::link("second", Class::Caches, &second))
        .unwrap_err();
    assert!(
        refused
            .message()
            .contains("already recorded for consumer first"),
        "{}",
        refused.message()
    );
    let refused = bindings
        .adopt(&Binding::link(
            "second",
            Class::Caches,
            home.join("sub/../second"),
        ))
        .unwrap_err();
    assert!(
        refused
            .message()
            .contains("already recorded for consumer first"),
        "{}",
        refused.message()
    );
}

#[test]
fn undo_keeps_the_applied_link_when_recording_fails() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    fs::create_dir(&link).unwrap();
    fs::write(link.join("keep.txt"), b"data").unwrap();

    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions { replace: true })
        .unwrap();
    let preserved = link.with_file_name("registry.barge-prior");

    use std::os::unix::fs::PermissionsExt;
    let state = fixture.barge.state_dir().to_path_buf();
    let original = fs::metadata(&state).unwrap().permissions();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o500)).unwrap();
    if fs::write(state.join("probe"), b"x").is_ok() {
        // A privileged account can still write; the failure cannot be staged.
        let _ = fs::remove_file(state.join("probe"));
        fs::set_permissions(&state, original).unwrap();
        return;
    }

    let refused = bindings.undo("cargo-registry").unwrap_err();
    assert!(!refused.message().is_empty());
    // The applied link is back, the preserved entry is where it was preserved,
    // and the record still describes both.
    assert_eq!(canonical(&link), canonical(&destination));
    assert_eq!(fs::read(preserved.join("keep.txt")).unwrap(), b"data");
    assert_eq!(bindings.list().unwrap().len(), 1);

    fs::set_permissions(&state, original).unwrap();
    bindings.undo("cargo-registry").unwrap();
    assert!(link.is_dir());
    assert_eq!(fs::read(link.join("keep.txt")).unwrap(), b"data");
    assert!(bindings.list().unwrap().is_empty());
}

#[test]
fn doctor_reports_ok_drifted_missing_and_unavailable() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let other = class_folder(&fixture, "cargo/git");
    let link = home(&fixture).join("registry");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();

    fs::write(fixture.base().join("stray.txt"), b"hello").unwrap();
    let report = fixture.barge.doctor().unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.problems(), 0);
    assert_eq!(report.binding_reports.len(), 1);
    assert_eq!(report.binding_reports[0].state, BindingState::Ok);
    assert_eq!(report.binding_reports[0].path, link);
    let volume = &report.volume_reports[0];
    assert_eq!(volume.name, "Builds");
    let layout = volume.layout.as_ref().unwrap();
    assert!(layout.agrees);
    assert!(layout.classes.iter().all(|class| class.exists));
    assert!(layout.unknown.contains(&fixture.base().join("stray.txt")));

    // Drifted: the link now points somewhere else.
    fs::remove_file(&link).unwrap();
    symlink(&other, &link).unwrap();
    let report = fixture.barge.doctor().unwrap();
    assert!(!report.ok);
    assert_eq!(report.problems(), 1);
    match &report.binding_reports[0].state {
        BindingState::Drifted {
            observed,
            expected,
            reason,
        } => {
            assert_eq!(observed.as_deref(), Some(canonical(&other).as_path()));
            assert_eq!(expected, &record.applied.value);
            assert!(reason.contains("somewhere else"), "{reason}");
        }
        other => panic!("expected drifted, got {other:?}"),
    }

    // Missing: nothing is at the target.
    fs::remove_file(&link).unwrap();
    let report = fixture.barge.doctor().unwrap();
    assert!(!report.ok);
    assert_eq!(report.binding_reports[0].state, BindingState::Missing);

    // Unavailable: the volume is away.
    fixture.os.add_volume(fixture.mount.clone(), None, 0);
    let report = fixture.barge.doctor().unwrap();
    assert!(!report.ok);
    assert_eq!(report.volume_reports[0].state, barge::VolumeState::Absent);
    assert!(report.volume_reports[0].layout.is_none());
    match &report.binding_reports[0].state {
        BindingState::Unavailable { reason } => assert!(reason.contains("absent"), "{reason}"),
        other => panic!("expected unavailable, got {other:?}"),
    }

    // The layout copies disagree.
    fixture
        .os
        .add_volume(fixture.mount.clone(), Some(UUID), TIB);
    fs::write(
        fixture.mount.join(".barge/layout.json"),
        r#"{"schema":"barge.layout/1","classes":{}}"#,
    )
    .unwrap();
    let report = fixture.barge.doctor().unwrap();
    let layout = report.volume_reports[0].layout.as_ref().unwrap();
    assert!(!layout.agrees);
    assert!(!report.ok);

    // A class folder is missing.
    fs::remove_dir_all(fixture.base().join("caches")).unwrap();
    let report = fixture.barge.doctor().unwrap();
    let layout = report.volume_reports[0].layout.as_ref().unwrap();
    assert!(layout.classes.iter().any(|class| !class.exists));
    assert!(!report.ok);
}

#[test]
fn doctor_and_bind_list_write_nothing_on_a_read_only_account() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();

    let before = snapshot(fixture.temp.path());
    let read = Barge::open_read_only_with(
        fixture.barge.state_dir(),
        fixture.os.clone(),
        fixture.clock.clone(),
    )
    .unwrap();
    assert_eq!(read.bindings().list().unwrap().len(), 1);
    let report = read.doctor().unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(before, snapshot(fixture.temp.path()));
}

#[test]
fn a_file_destination_plans_applies_adopts_undoes_and_reports_ok() {
    let fixture = Fixture::new();
    fixture.register();
    let vms = vms_layout(&fixture);
    let disk = vms.join("colima-effigy/disk");
    fs::create_dir(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(&fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);

    let plan = bindings.plan(&binding).unwrap();
    assert_eq!(plan.before, Observed::Absent);
    assert_eq!(
        plan.after,
        Observed::Link {
            destination: canonical(&disk)
        },
        "a regular file is a destination, resolved as the link will hold it"
    );
    assert_eq!(plan.destination_identity, identity(&disk));
    assert!(!plan.replace);

    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    assert_eq!(canonical(&link), canonical(&disk));
    assert_eq!(record.applied.value, canonical(&disk));
    assert_eq!(record.applied.identity, Some(identity(&disk)));
    assert_eq!(fs::read(&link).unwrap(), b"disk-image");
    assert!(fixture.barge.doctor().unwrap().ok);

    bindings.undo("colima-disk").unwrap();
    assert!(fs::symlink_metadata(&link).is_err());
    assert_eq!(
        fs::read(&disk).unwrap(),
        b"disk-image",
        "undo never follows the link"
    );

    // Adopt records a file link that is already there, without changing it.
    symlink(&disk, &link).unwrap();
    let adopted = bindings
        .adopt(&Binding::link("colima-disk", Class::Vms, &link))
        .unwrap();
    assert_eq!(adopted.applied.value, canonical(&disk));
    assert_eq!(adopted.applied.identity, Some(identity(&disk)));
    assert_eq!(
        adopted.prior,
        Prior::Link {
            destination: disk.clone(),
            extra: Default::default(),
        }
    );
    assert!(fixture.barge.doctor().unwrap().ok);
    bindings.undo("colima-disk").unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), disk);

    // A file destination may not be reached through a link that leaves the class
    // folder, and the plan says so.
    let outside = fixture.temp.child("outside-disk");
    fs::write(&outside, b"elsewhere").unwrap();
    let sneak = vms.join("colima-effigy/sneak");
    symlink(&outside, &sneak).unwrap();
    let refused = bindings
        .plan(&Binding::link("sneak", Class::Vms, &link).to(&sneak))
        .unwrap_err();
    assert!(
        refused.message().contains("outside the vms class folder"),
        "{}",
        refused.message()
    );
}

#[test]
fn apply_refuses_a_file_destination_replaced_since_the_plan() {
    let fixture = Fixture::new();
    fixture.register();
    let vms = vms_layout(&fixture);
    let disk = vms.join("colima/disk");
    fs::create_dir(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(&fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);

    let plan = bindings.plan(&binding).unwrap();
    replace_file(&disk, b"another disk");
    let refused = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap_err();
    assert!(
        refused.message().contains("replaced since it was planned"),
        "{}",
        refused.message()
    );
    assert!(fs::symlink_metadata(&link).is_err(), "nothing was linked");
    assert!(bindings.list().unwrap().is_empty());
}

#[test]
fn doctor_notes_a_replaced_file_destination_and_adopt_refreshes_it() {
    let fixture = Fixture::new();
    fixture.register();
    let vms = vms_layout(&fixture);
    let disk = vms.join("colima/disk");
    fs::create_dir(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(&fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);
    let plan = bindings.plan(&binding).unwrap();
    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    assert!(fixture.barge.doctor().unwrap().ok);

    // The tool replaces its disk at the same path: the link still reaches a file,
    // but not the one Barge linked.
    replace_file(&disk, b"a fresh disk");
    let report = fixture.barge.doctor().unwrap();
    assert!(
        report.ok,
        "a same-path replacement is a note, not a problem"
    );
    assert_eq!(report.problems(), 0);
    match &report.binding_reports[0].state {
        BindingState::IdentityChanged {
            expected_identity,
            observed_identity,
            ..
        } => {
            assert_eq!(*expected_identity, record.applied.identity.unwrap());
            assert_eq!(*observed_identity, identity(&disk));
            assert_ne!(expected_identity, observed_identity);
        }
        other => panic!("expected identity note, got {other:?}"),
    }

    let refreshed = bindings.adopt(&binding).unwrap();
    assert_eq!(refreshed.applied.value, canonical(&disk));
    assert_eq!(refreshed.applied.identity, Some(identity(&disk)));
    assert_eq!(refreshed.prior, record.prior, "refresh keeps undo history");
    assert!(fixture.barge.doctor().unwrap().ok);
}

#[test]
fn apply_records_the_volume_beside_the_identity() {
    let fixture = Fixture::new();
    bound_disk(&fixture);

    let records = fixture.barge.bindings().list().unwrap();
    assert_eq!(records.len(), 1);
    match &records[0].target {
        BindingTarget::Link { volume, .. } => {
            assert_eq!(volume.as_ref(), Some(&registered(UUID)));
        }
        other => panic!("expected a link target, got {other:?}"),
    }
    assert!(records[0].applied.identity.is_some());
}

#[test]
fn a_remount_of_the_same_volume_and_entry_reads_ok_and_writes_nothing() {
    let fixture = Fixture::new();
    bound_disk(&fixture);
    edit_bindings(&fixture, remount);
    let before = snapshot(fixture.temp.path());

    let report = fixture.barge.doctor().unwrap();

    assert!(report.ok, "{report:?}");
    assert_eq!(report.binding_reports[0].state, BindingState::Ok);
    assert_eq!(before, snapshot(fixture.temp.path()));
}

#[test]
fn a_remount_that_also_replaces_the_entry_is_still_a_note() {
    let fixture = Fixture::new();
    let (disk, _) = bound_disk(&fixture);
    edit_bindings(&fixture, remount);
    replace_file(&disk, b"a fresh disk");

    let report = fixture.barge.doctor().unwrap();

    assert!(report.ok, "a same-path replacement is a note");
    assert!(matches!(
        report.binding_reports[0].state,
        BindingState::IdentityChanged { .. }
    ));
}

#[test]
fn a_different_volume_uuid_with_the_same_inode_is_still_a_note() {
    let fixture = Fixture::new();
    bound_disk(&fixture);
    edit_bindings(&fixture, |document| {
        document["bindings"][0]["target"]["volume"] =
            serde_json::json!({"state": "registered", "uuid": OTHER_UUID});
    });

    let report = fixture.barge.doctor().unwrap();

    match &report.binding_reports[0].state {
        BindingState::IdentityChanged {
            expected_identity,
            observed_identity,
            expected_volume,
            observed_volume,
        } => {
            // The device and inode match: the volume is the only evidence.
            assert_eq!(expected_identity, observed_identity);
            assert_eq!(expected_volume.as_deref(), Some(OTHER_UUID));
            assert_eq!(observed_volume.as_deref(), Some(UUID));
        }
        other => panic!("expected identity note, got {other:?}"),
    }
}

#[test]
fn a_destination_recorded_as_unregistered_is_compared_by_device_and_inode() {
    let fixture = Fixture::new();
    bound_disk(&fixture);
    // The record came from a destination off every registered filesystem, such as a
    // nested mount that has since gone. Its device number is now different, so the
    // same inode on the registered volume is a change, not a remount.
    edit_bindings(&fixture, |document| {
        document["bindings"][0]["target"]["volume"] = serde_json::json!({"state": "unregistered"});
        remount(document);
    });

    let report = fixture.barge.doctor().unwrap();

    match &report.binding_reports[0].state {
        BindingState::IdentityChanged {
            expected_volume,
            observed_volume,
            ..
        } => {
            assert_eq!(expected_volume, &None);
            assert_eq!(observed_volume.as_deref(), Some(UUID));
        }
        other => panic!("expected identity note, got {other:?}"),
    }
}

#[test]
fn a_legacy_record_without_a_volume_reads_clean_and_adopt_records_it() {
    let fixture = Fixture::new();
    let (disk, link) = bound_disk(&fixture);
    edit_bindings(&fixture, |document| {
        document["bindings"][0]["target"]
            .as_object_mut()
            .unwrap()
            .remove("volume");
        remount(document);
    });
    let before = snapshot(fixture.temp.path());

    // A read-only account reads the legacy record and writes nothing.
    let read = Barge::open_read_only_with(
        fixture.barge.state_dir(),
        fixture.os.clone(),
        fixture.clock.clone(),
    )
    .unwrap();
    let report = read.doctor().unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.binding_reports[0].state, BindingState::Ok);
    assert_eq!(before, snapshot(fixture.temp.path()));

    // The next mutating operation records the volume UUID.
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);
    let adopted = fixture.barge.bindings().adopt(&binding).unwrap();
    match adopted.target {
        BindingTarget::Link { volume, .. } => {
            assert_eq!(volume, Some(registered(UUID)));
        }
        other => panic!("expected a link target, got {other:?}"),
    }
    assert_eq!(adopted.applied.identity, Some(identity(&disk)));
    assert!(fixture.barge.doctor().unwrap().ok);
}

#[test]
fn a_legacy_record_still_catches_a_replaced_entry() {
    let fixture = Fixture::new();
    let (disk, _) = bound_disk(&fixture);
    edit_bindings(&fixture, |document| {
        document["bindings"][0]["target"]
            .as_object_mut()
            .unwrap()
            .remove("volume");
    });
    replace_file(&disk, b"a fresh disk");

    let report = fixture.barge.doctor().unwrap();

    assert!(matches!(
        report.binding_reports[0].state,
        BindingState::IdentityChanged { .. }
    ));
}

#[test]
fn adopt_refresh_refuses_a_consumer_recorded_at_a_different_target_or_class() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let vms = vms_layout(&fixture);
    fs::create_dir_all(fixture.base().join("caches")).unwrap();
    let disk = vms.join("colima/disk");
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(&fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);
    let plan = bindings.plan(&binding).unwrap();
    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    let document_path = fixture.barge.state_dir().join("bindings.json");
    let document = fs::read(&document_path).unwrap();

    let different_target = Binding::link("colima-disk", Class::Vms, home(&fixture).join("other"));
    let refused = bindings.adopt(&different_target).unwrap_err();
    assert!(refused.message().contains("different target or class"));
    assert_eq!(fs::read(&document_path).unwrap(), document);
    assert_eq!(bindings.list().unwrap(), vec![record.clone()]);

    let different_class = Binding::link("colima-disk", Class::Caches, &link);
    let refused = bindings.adopt(&different_class).unwrap_err();
    assert!(refused.message().contains("different target or class"));
    assert_eq!(fs::read(&document_path).unwrap(), document);
    assert_eq!(bindings.list().unwrap(), vec![record]);
}

#[test]
fn adopt_refresh_refuses_a_link_that_now_resolves_to_another_destination() {
    let fixture = Fixture::new();
    fixture.register();
    let vms = vms_layout(&fixture);
    let disk = vms.join("colima/disk");
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(&fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);
    let plan = bindings.plan(&binding).unwrap();
    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    let document_path = fixture.barge.state_dir().join("bindings.json");
    let document = fs::read(&document_path).unwrap();

    let alternate = vms.join("colima/other-disk");
    fs::write(&alternate, b"another disk").unwrap();
    fs::remove_file(&link).unwrap();
    symlink(&alternate, &link).unwrap();

    let refused = bindings.adopt(&binding).unwrap_err();
    assert!(refused.message().contains("not its recorded destination"));
    assert_eq!(fs::read_link(&link).unwrap(), alternate);
    assert_eq!(fs::read(&document_path).unwrap(), document);
    assert_eq!(bindings.list().unwrap(), vec![record]);
}

#[test]
fn adopt_refresh_refuses_a_different_requested_destination() {
    let fixture = Fixture::new();
    fixture.register();
    let vms = vms_layout(&fixture);
    let disk = vms.join("colima/disk");
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    fs::write(&disk, b"disk-image").unwrap();
    let link = home(&fixture).join("disk");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("colima-disk", Class::Vms, &link).to(&disk);
    let plan = bindings.plan(&binding).unwrap();
    let record = bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    let document_path = fixture.barge.state_dir().join("bindings.json");
    let document = fs::read(&document_path).unwrap();

    let alternate = vms.join("colima/other-disk");
    fs::write(&alternate, b"another disk").unwrap();
    let requested = Binding::link("colima-disk", Class::Vms, &link).to(&alternate);
    let refused = bindings.adopt(&requested).unwrap_err();
    assert!(refused.message().contains("not the requested"));
    assert_eq!(fs::read(&document_path).unwrap(), document);
    assert_eq!(bindings.list().unwrap(), vec![record]);
}

#[test]
fn undo_works_when_the_volume_is_absent() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let destination = class_folder(&fixture, "cargo/registry");
    let link = home(&fixture).join("registry");
    let binding = Binding::link("cargo-registry", Class::Caches, &link).to(&destination);
    let bindings = fixture.barge.bindings();
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();
    fs::rename(&destination, destination.with_extension("away")).unwrap();
    bindings.undo("cargo-registry").unwrap();
    assert!(fs::symlink_metadata(link).is_err());
}

#[test]
fn registration_rejects_a_folder_inside_a_mount() {
    let fixture = Fixture::new();
    let folder = fixture.mount.join("ordinary-folder");
    fs::create_dir(&folder).unwrap();
    assert!(fixture
        .barge
        .register_volume(barge::VolumeRegistration::new("fake", folder))
        .is_err());
}
