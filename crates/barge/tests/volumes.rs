//! Removing a volume registration: what it refuses, what it forgets and what it
//! leaves alone. Every fixture is a temporary directory with a fake volume
//! identity; nothing here touches a real drive.

// An integration test target is its own crate, and its fixture helpers are not
// inside a `#[test]` function, where `clippy.toml` grants the exception. Tests
// may unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;

use barge::{Absent, Class, Mode, Placement, RamRegistration, VolumeRegistration, VolumeState};
use common::{Fixture, OTHER_UUID, TIB};

/// Place one class on the registered volume.
fn place(fixture: &Fixture, class: Class, path: &str) {
    fixture
        .barge
        .set_layout(
            class,
            Placement {
                volume: "Builds".into(),
                path: path.into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
}

/// A volume the operator registered is forgotten only once nothing lives on it,
/// and the areas that hold no roots go with the record. An area left naming a
/// volume that is gone used to make `volume list` and `status` refuse the whole
/// account.
#[test]
fn volume_removal_refuses_any_root_and_forgets_empty_areas() {
    let fixture = Fixture::new();
    fixture.register();
    let pool = fixture.area("pool");
    fixture.area("cache");
    let root = pool.create_root("slot").unwrap();

    let held = pool.hold(&root.id, Mode::Exclusive).unwrap();
    let refused = fixture.barge.remove_volume("Builds").unwrap_err();
    let message = refused.message().to_owned();
    assert!(message.contains("volume Builds holds 1 root"), "{message}");
    assert!(
        message.contains(&root.path.display().to_string()),
        "{message}"
    );
    assert!(message.contains("a held root"), "{message}");
    assert!(message.contains("evict or prune it"), "{message}");
    assert_eq!(fixture.barge.volumes().unwrap().len(), 1);
    drop(held);

    // Releasing the hold is not enough: an idle root is still data the removal
    // would leave untracked.
    let refused = fixture.barge.remove_volume("Builds").unwrap_err();
    assert!(refused.message().contains("an idle root"), "{refused}");
    assert!(refused.message().contains("evict or prune it"), "{refused}");

    pool.evict(&root.id).unwrap();
    let removal = fixture.barge.remove_volume("Builds").unwrap();
    assert_eq!(removal.name, "Builds");
    assert!(!removal.ejected);
    assert_eq!(removal.areas, ["test/cache", "test/pool"]);
    assert!(fixture.barge.volumes().unwrap().is_empty());
    assert!(fixture.barge.areas().unwrap().is_empty());
    assert!(fixture.barge.area_statuses(None).unwrap().is_empty());
    assert!(fixture.barge.status().unwrap().is_empty());
    assert!(fixture.barge.volume("Builds").is_err());
}

/// A placement naming a volume that is gone is drift every later status would
/// report, so the placement has to move first.
#[test]
fn volume_removal_refuses_while_a_class_is_placed_on_it() {
    let fixture = Fixture::new();
    fixture.register();
    place(&fixture, Class::Caches, "caches");
    place(&fixture, Class::Vms, "vms");

    let refused = fixture.barge.remove_volume("Builds").unwrap_err();
    assert!(
        refused
            .message()
            .contains("volume Builds still holds classes caches and vms"),
        "{refused}"
    );
    assert_eq!(fixture.barge.volumes().unwrap().len(), 1);
    assert_eq!(fixture.barge.layout().unwrap().classes.len(), 2);

    // Once the placements move to another volume, this one can go.
    let other = fixture.temp.folder("Other").unwrap();
    fixture.os.add_volume(other.clone(), Some(OTHER_UUID), TIB);
    fixture
        .barge
        .register_volume(VolumeRegistration::new("Other", other))
        .unwrap();
    for (class, path) in [(Class::Caches, "caches"), (Class::Vms, "vms")] {
        fixture
            .barge
            .set_layout(
                class,
                Placement {
                    volume: "Other".into(),
                    path: path.into(),
                    absent: Absent::Fail,
                    extra: Default::default(),
                },
            )
            .unwrap();
    }
    fixture.barge.remove_volume("Builds").unwrap();
    let names = fixture
        .barge
        .volumes()
        .unwrap()
        .into_iter()
        .map(|volume| volume.spec().name.clone())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Other"]);
}

#[test]
fn removing_a_tmpfs_ram_volume_leaves_the_operators_mount_alone() {
    let fixture = Fixture::new();
    let mount = fixture.temp.folder("ram-mount").unwrap();
    let volume = fixture
        .barge
        .register_ram_volume(RamRegistration {
            name: "RAM".into(),
            size_bytes: 1024 * 1024 * 1024,
            mount: Some(mount.clone()),
            reserve_bytes: None,
        })
        .unwrap();
    assert_eq!(volume.state().unwrap(), VolumeState::Absent);
    fixture.barge.scratch("RAM", "compat").unwrap();

    let removal = fixture.barge.remove_volume("RAM").unwrap();
    // A tmpfs mount belongs to the operator, so nothing is ejected. A RAM
    // scratch area is scoped to its volume, so only its suffix is fixed.
    assert!(!removal.ejected);
    assert_eq!(removal.areas.len(), 1);
    assert!(
        removal.areas[0].ends_with("/compat"),
        "{}",
        removal.areas[0]
    );
    assert!(fixture.barge.volumes().unwrap().is_empty());
    assert!(volume.spec().mount.is_dir());
    let _ = fs::metadata(&mount);
}
