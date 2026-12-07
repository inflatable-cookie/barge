//! Forward compatibility of the operator and state files Barge shares with a
//! consumer.
//!
//! A consumer pinned to an older Barge reads these files too. A field that a
//! newer writer adds must not break that reader, and a write by the older build
//! must not drop it. Each test puts an unknown top-level field and unknown
//! per-record fields into a real file, drives a real write through the public
//! API, and reads the file back.
//!
//! Nothing here touches a real drive: every fixture is a temporary directory
//! with a fake volume identity.

// An integration test target is its own crate, and its fixture helpers are not
// inside a `#[test]` function, where `clippy.toml` grants the exception. Tests
// may unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use barge::container::{
    ContainerClass, ContainerLeaseOutcome, ContainerLeaseRequest, ContainerOwner,
};
use barge::{Absent, ApplyOptions, Binding, Class, Mode, Placement, RamRegistration};
use common::Fixture;
use serde_json::{json, Value};

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap_or_else(|error| {
        panic!("cannot read {}: {error}", path.display());
    }))
    .unwrap_or_else(|error| panic!("cannot parse {}: {error}", path.display()))
}

fn write_json(path: &Path, document: &Value) {
    fs::write(path, serde_json::to_vec_pretty(document).unwrap()).unwrap();
}

/// Add `fields` to the JSON object at `path`, keeping every other field.
fn add_fields(path: &Path, fields: Value) {
    let mut document = read_json(path);
    let object = document
        .as_object_mut()
        .unwrap_or_else(|| panic!("{} is not an object", path.display()));
    for (name, value) in fields.as_object().unwrap() {
        object.insert(name.clone(), value.clone());
    }
    write_json(path, &document);
}

/// Place one class, the minimum the binding and layout tests need.
fn layout_for(fixture: &Fixture, class: Class, path: &str) {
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

#[test]
fn volumes_json_keeps_unknown_fields_through_a_write() {
    let fixture = Fixture::new();
    fixture.register();
    let path = fixture.barge.state_dir().join("volumes.json");

    let mut document = read_json(&path);
    document["future_document"] = json!({"version": 2});
    document["volumes"][0]["future_volume"] = json!({"tenant": "nucleus", "lanes": [1, 2]});
    write_json(&path, &document);

    // A second registration reads the file (ignoring what it does not know) and
    // writes the whole document back.
    fixture.register();

    let document = read_json(&path);
    assert_eq!(document["future_document"], json!({"version": 2}));
    assert_eq!(
        document["volumes"][0]["future_volume"],
        json!({"tenant": "nucleus", "lanes": [1, 2]})
    );

    // The reader used the record, and the API exposes what it kept.
    let volumes = fixture.barge.volumes().unwrap();
    assert_eq!(volumes.len(), 1);
    assert_eq!(volumes[0].spec().name, "Builds");
    assert_eq!(
        volumes[0].spec().extra.get("future_volume"),
        Some(&json!({"tenant": "nucleus", "lanes": [1, 2]}))
    );
    assert_eq!(fixture.barge.status().unwrap().len(), 1);
}

#[test]
fn a_future_volumes_file_still_loads_and_reports() {
    // The shape a newer Barge would write: an extra top-level field, a disk
    // record with extra fields, and a RAM record whose declaration and nested
    // RAM object both carry fields this build does not know.
    let fixture = Fixture::new();
    let ram_mount = fixture.temp.folder("ram-mount").unwrap();
    let document = json!({
        "schema": "barge.volumes/1",
        "future_document": {"written_by": "barge/9"},
        "volumes": [
            {
                "name": "Builds",
                "uuid": common::UUID,
                "mount": fixture.mount,
                "root_dir": "",
                "availability": "permanent",
                "durability": "expendable",
                // A whole u64 survives the lenient read: kept fields must not
                // cost the arithmetic its range.
                "reserve_bytes": 18446744073709551615_u64,
                "floor_bytes": 0,
                "future_volume": {"tier": "fast", "shards": [{"name": "one"}]}
            },
            {
                "name": "RAM",
                "uuid": "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE",
                "mount": ram_mount,
                "root_dir": "barge-ram-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "availability": "ephemeral",
                "durability": "expendable",
                "reserve_bytes": 268435456,
                "floor_bytes": 0,
                "ram": {"size_bytes": 1073741824, "source": "tmpfs", "future_ram": {"pin": true}},
                "future_volume": {"tier": "memory"}
            }
        ]
    });
    write_json(&fixture.barge.state_dir().join("volumes.json"), &document);

    let volumes = fixture.barge.volumes().unwrap();
    assert_eq!(
        volumes
            .iter()
            .map(|volume| volume.spec().name.as_str())
            .collect::<Vec<_>>(),
        ["Builds", "RAM"]
    );
    let status = fixture.barge.status().unwrap();
    assert_eq!(status.len(), 2);
    assert_eq!(status[0].spec.reserve_bytes, u64::MAX);
    assert_eq!(status[0].spec.ram, None);
    assert_eq!(
        status[1].spec.ram.as_ref().unwrap().extra.get("future_ram"),
        Some(&json!({"pin": true}))
    );
}

#[test]
fn ram_volumes_keep_unknown_fields_through_a_write() {
    let fixture = Fixture::new();
    let mount = fixture.temp.folder("ram-mount").unwrap();
    fixture
        .barge
        .register_ram_volume(RamRegistration {
            name: "RAM".into(),
            size_bytes: 1024 * 1024 * 1024,
            mount: Some(mount.clone()),
            reserve_bytes: None,
        })
        .unwrap();
    let path = fixture.barge.state_dir().join("volumes.json");
    let mut document = read_json(&path);
    document["volumes"][0]["future_volume"] = json!({"tier": "memory"});
    document["volumes"][0]["ram"]["future_ram"] = json!({"prefetch": true});
    write_json(&path, &document);

    // A changed reserve rewrites the record.
    let volume = fixture
        .barge
        .register_ram_volume(RamRegistration {
            name: "RAM".into(),
            size_bytes: 1024 * 1024 * 1024,
            mount: Some(mount),
            reserve_bytes: Some(512 * 1024 * 1024),
        })
        .unwrap();
    assert_eq!(volume.spec().reserve_bytes, 512 * 1024 * 1024);

    let document = read_json(&path);
    assert_eq!(
        document["volumes"][0]["future_volume"],
        json!({"tier": "memory"})
    );
    assert_eq!(
        document["volumes"][0]["ram"]["future_ram"],
        json!({"prefetch": true})
    );
}

#[test]
fn layout_json_keeps_unknown_fields_and_an_unknown_class_through_a_write() {
    let fixture = Fixture::new();
    fixture.register();
    layout_for(&fixture, Class::Caches, "caches");

    let account = fixture.barge.state_dir().join("layout.json");
    let mut document = read_json(&account);
    document["future_document"] = json!({"reviewed_by": "operator"});
    document["classes"]["caches"]["future_placement"] = json!({"owner": "oxide"});
    // A class a newer Barge knows. This build cannot place it, so it keeps the
    // entry verbatim and leaves it out of the placements it uses.
    document["classes"]["models"] = json!({"volume": "Builds", "path": "models"});
    write_json(&account, &document);

    // A newer writer records the same class entries on the volume's own copy.
    let volume_copy = fixture.base().join(".barge/layout.json");
    let mut record = read_json(&volume_copy);
    record["classes"]["caches"]["future_placement"] = json!({"owner": "oxide"});
    record["classes"]["models"] = json!({"volume": "Builds", "path": "models"});
    write_json(&volume_copy, &record);

    layout_for(&fixture, Class::Scratch, "scratch");

    let document = read_json(&account);
    assert_eq!(
        document["future_document"],
        json!({"reviewed_by": "operator"})
    );
    assert_eq!(
        document["classes"]["caches"]["future_placement"],
        json!({"owner": "oxide"})
    );
    assert_eq!(
        document["classes"]["models"],
        json!({"volume": "Builds", "path": "models"})
    );

    // The record the volume carries keeps the same fields, so the two records
    // still agree.
    let volume_record = read_json(&fixture.base().join(".barge/layout.json"));
    assert_eq!(
        volume_record["classes"]["caches"]["future_placement"],
        json!({"owner": "oxide"})
    );
    assert_eq!(
        volume_record["classes"]["models"],
        json!({"volume": "Builds", "path": "models"})
    );
    assert!(!fixture.barge.layout_disagrees("Builds").unwrap());

    let layout = fixture.barge.layout().unwrap();
    assert!(layout.classes.contains_key(&Class::Caches));
    assert!(layout.classes.contains_key(&Class::Scratch));
    assert!(layout.unknown_classes.contains_key("models"));
    assert_eq!(
        fixture
            .barge
            .resource_path(Class::Scratch, None)
            .unwrap()
            .path
            .file_name()
            .unwrap(),
        "scratch"
    );
}

#[test]
fn area_records_keep_unknown_fields_through_a_write() {
    let fixture = Fixture::new();
    fixture.register();
    let area = fixture.area("cache");
    area.create_root("slot").unwrap();

    let path = fixture
        .barge
        .state_dir()
        .join("areas")
        .join("test.cache.json");
    add_fields(&path, json!({"future_area": {"pin": "durable"}}));

    // Relocating the area rewrites its stored declaration from the one it read.
    let moved = fixture
        .barge
        .relocate_area(
            &barge::area::AreaKey::new("test", "cache").unwrap(),
            "test/moved",
        )
        .unwrap();
    assert_eq!(moved.effective_folder(), "test/moved");
    assert_eq!(
        moved.extra.get("future_area"),
        Some(&json!({"pin": "durable"}))
    );

    let document = read_json(&path);
    assert_eq!(document["future_area"], json!({"pin": "durable"}));
    let stored = fixture.barge.find_area("test/cache").unwrap();
    assert_eq!(
        stored.record().extra.get("future_area"),
        Some(&json!({"pin": "durable"}))
    );
    assert_eq!(stored.list().unwrap().roots.len(), 1);
}

#[test]
fn bindings_json_keeps_unknown_fields_through_a_write() {
    let fixture = Fixture::new();
    fixture.register();
    layout_for(&fixture, Class::Caches, "caches");
    let destination = fixture.base().join("caches/oxide");
    fs::create_dir_all(&destination).unwrap();
    let first = fixture.home.join("first");
    let bindings = fixture.barge.bindings();
    let binding = Binding::link("oxide", Class::Caches, &first).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();

    let path = fixture.barge.state_dir().join("bindings.json");
    let mut document = read_json(&path);
    document["future_document"] = json!({"migrated": true});
    document["bindings"][0]["future_binding"] = json!({"adopted": "by hand"});
    document["bindings"][0]["applied"]["future_applied"] = json!({"actor": "operator"});
    write_json(&path, &document);

    // A second binding rewrites the whole document from the records it read.
    let second = fixture.home.join("second");
    let binding = Binding::link("nucleus", Class::Caches, &second).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();

    let document = read_json(&path);
    assert_eq!(document["future_document"], json!({"migrated": true}));
    let oxide = document["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["consumer"] == "oxide")
        .unwrap();
    assert_eq!(oxide["future_binding"], json!({"adopted": "by hand"}));
    assert_eq!(
        oxide["applied"]["future_applied"],
        json!({"actor": "operator"})
    );
    let records = fixture.barge.bindings().list().unwrap();
    assert_eq!(records.len(), 2);
    let oxide = records
        .iter()
        .find(|record| record.consumer == "oxide")
        .unwrap();
    assert_eq!(
        oxide.extra.get("future_binding"),
        Some(&json!({"adopted": "by hand"}))
    );
}

#[test]
fn root_markers_pins_and_activity_keep_unknown_fields() {
    let fixture = Fixture::new();
    fixture.register();
    let area = fixture.area("pool");
    let root = area.create_root("slot").unwrap();
    let directory = area.location().unwrap().path().unwrap().to_path_buf();

    // A marker with a field this build does not know still names an owned root,
    // and a rewrite of the marker would keep the field.
    let marker = root.path.join(".barge-root.json");
    add_fields(&marker, json!({"future_marker": {"adopted_from": "tmp"}}));
    let listing = area.list().unwrap();
    assert_eq!(listing.roots.len(), 1);
    assert!(listing.stragglers.is_empty());

    // Pins are written once and read by existence; an unknown field must not
    // make the root look unpinned.
    area.pin(&root.id, "keep for review").unwrap();
    let pin = directory
        .join(".barge/pins")
        .join(format!("{}.json", root.id));
    add_fields(&pin, json!({"future_pin": {"acknowledged": true}}));
    assert!(area.list().unwrap().roots[0].pinned);
    let kept = read_json(&pin);
    assert_eq!(kept["future_pin"], json!({"acknowledged": true}));

    // Every hold release rewrites the activity record from the one it read.
    let activity = directory
        .join(".barge/activity")
        .join(format!("{}.json", root.id));
    add_fields(&activity, json!({"future_activity": {"source": "worker"}}));
    {
        let _hold = area.hold(&root.id, Mode::Exclusive).unwrap();
    }
    let recorded = read_json(&activity);
    assert_eq!(
        recorded["future_activity"],
        json!({"source": "worker"}),
        "the release kept the field a newer writer added"
    );
    area.unpin(&root.id).unwrap();
    assert!(!area.list().unwrap().roots[0].pinned);
}

#[test]
fn machine_lease_holds_keep_unknown_fields_through_a_write() {
    let fixture = Fixture::new();
    let path = fixture.barge.state_dir().join("machine-leases.json");
    write_json(
        &path,
        &json!({
            "schema": "barge.machine-leases/1",
            "future_document": {"clock": "monotonic"},
            "machines": {
                "pc": {
                    "hold": {"reason": "patching", "future_hold": {"since": 42}},
                    "slots": {},
                    "future_machine": {"labels": ["desk"]}
                }
            }
        }),
    );

    fixture
        .barge
        .machine_hold("pc", Some("installing".into()))
        .unwrap();

    let document = read_json(&path);
    assert_eq!(document["future_document"], json!({"clock": "monotonic"}));
    assert_eq!(
        document["machines"]["pc"]["future_machine"],
        json!({"labels": ["desk"]})
    );
    assert_eq!(document["machines"]["pc"]["hold"]["reason"], "installing");
    assert_eq!(
        document["machines"]["pc"]["hold"]["future_hold"],
        json!({"since": 42})
    );

    fixture.barge.machine_release("pc").unwrap();
    let document = read_json(&path);
    assert_eq!(
        document["machines"]["pc"]["future_machine"],
        json!({"labels": ["desk"]})
    );
    assert!(fixture.barge.machine_status().unwrap().holds.is_empty());
}

#[test]
fn container_profiles_and_lease_records_ignore_unknown_fields() {
    let fixture = Fixture::new();
    write_json(
        &fixture.barge.state_dir().join("container-profiles.json"),
        &json!({
            "future_document": {"runtime": "colima"},
            "profiles": [{"name": "test", "max": 1, "future_profile": {"cpu": 4}}]
        }),
    );
    let lease = fixture
        .barge
        .container_lease(&ContainerLeaseRequest {
            profile: "test".to_owned(),
            project: "compat".to_owned(),
            owner: ContainerOwner::Checkout(fixture.home.clone()),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        })
        .unwrap();
    let ContainerLeaseOutcome::Leased(lease) = lease else {
        panic!("expected a lease, got {lease:?}");
    };
    let id = lease.id().to_owned();
    drop(lease);

    let record = fixture
        .barge
        .state_dir()
        .join("container-leases")
        .join(format!("{id}.json"));
    add_fields(&record, json!({"future_lease": {"runtime": "podman"}}));

    let status = fixture.barge.container_status().unwrap();
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].id, id);

    fixture.barge.container_return(&id).unwrap();
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn binding_nested_records_keep_unknown_fields_through_a_write() {
    let fixture = Fixture::new();
    fixture.register();
    layout_for(&fixture, Class::Caches, "caches");
    let destination = fixture.base().join("caches/oxide");
    fs::create_dir_all(&destination).unwrap();
    let bindings = fixture.barge.bindings();

    // One consumer replaces an existing link, so its record keeps a link as
    // what was there; the other replaces nothing, so its record keeps an
    // `absent` with no fields of its own.
    let linked = fixture.home.join("linked");
    symlink(&destination, &linked).unwrap();
    for (consumer, link) in [
        ("oxide", &linked),
        ("nucleus", &fixture.home.join("absent")),
    ] {
        let binding = Binding::link(consumer, Class::Caches, link).to(&destination);
        let plan = bindings.plan(&binding).unwrap();
        bindings
            .apply(&binding, &plan, ApplyOptions::default())
            .unwrap();
    }

    let path = fixture.barge.state_dir().join("bindings.json");
    let mut document = read_json(&path);
    for record in document["bindings"].as_array_mut().unwrap() {
        record["future_record"] = json!({"by": "barge/9"});
        record["target"]["future_target"] = json!({"purpose": "outputs"});
        record["prior"]["future_prior"] = json!({"reason": "recorded"});
        record["applied"]["future_applied"] = json!({"actor": "operator"});
        record["applied"]["identity"]["future_identity"] = json!({"note": "same inode"});
    }
    write_json(&path, &document);

    // A third binding rewrites the whole document from the records it read.
    let later = fixture.home.join("later");
    let binding = Binding::link("effigy", Class::Caches, &later).to(&destination);
    let plan = bindings.plan(&binding).unwrap();
    bindings
        .apply(&binding, &plan, ApplyOptions::default())
        .unwrap();

    let document = read_json(&path);
    let kinds = document["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["prior"]["state"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(kinds.contains(&"link".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"absent".to_string()), "{kinds:?}");
    // The record the rewrite created is new, so the kept fields belong to the
    // two records it read.
    let rewritten = document["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["consumer"] != "effigy")
        .collect::<Vec<_>>();
    assert_eq!(rewritten.len(), 2);
    for record in rewritten {
        assert_eq!(record["future_record"], json!({"by": "barge/9"}));
        assert_eq!(
            record["target"]["future_target"],
            json!({"purpose": "outputs"})
        );
        assert_eq!(
            record["prior"]["future_prior"],
            json!({"reason": "recorded"})
        );
        assert_eq!(
            record["applied"]["future_applied"],
            json!({"actor": "operator"})
        );
        assert_eq!(
            record["applied"]["identity"]["future_identity"],
            json!({"note": "same inode"})
        );
    }
}

#[test]
fn legacy_workflow_bindings_and_scratch_defaults_keep_unknown_fields() {
    let fixture = Fixture::new();
    fixture.register();
    let repository = fixture.temp.folder("repo").unwrap();
    let consumer = repository.to_string_lossy().into_owned();

    // Seed a legacy `workflow` binding with extra fields alongside a normal `link` binding,
    // and verify another write preserves all unknown fields on the legacy workflow record.
    let path = fixture.barge.state_dir().join("bindings.json");
    let mut seed = json!({
        "schema": "barge.bindings/1",
        "bindings": [{
            "consumer": consumer,
            "class": "scratch",
            "kind": "workflow",
            "future_record": {"by": "barge/9"},
            "target": {
                "kind": "workflow",
                "repository": repository,
                "project": "repo",
                "file": "AGENTS.local.md",
                "future_target": {"note": "local file"}
            },
            "applied": {
                "value": fixture.base().join("scratch/repo"),
                "at_unix_ms": 1,
                "future_applied": {"actor": "operator"}
            },
            "prior": {
                "state": "in_place",
                "future_prior": {"note": "in place"}
            }
        }]
    });
    write_json(&path, &seed);
    let _ = &mut seed;

    // A second unrelated binding write (`bindings().apply`) preserves the unknown fields on the legacy record.
    fs::create_dir_all(fixture.base().join("caches/cargo")).unwrap();
    layout_for(&fixture, Class::Caches, "caches");
    let link = fixture.temp.child("cargo-link");
    let binding =
        barge::Binding::link("cargo", Class::Caches, &link).to(fixture.base().join("caches/cargo"));
    let plan = fixture.barge.bindings().plan(&binding).unwrap();
    fixture
        .barge
        .bindings()
        .apply(&binding, &plan, Default::default())
        .unwrap();

    let document = read_json(&path);
    let record = document["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["consumer"] == consumer.as_str())
        .cloned()
        .unwrap();
    assert_eq!(record["future_record"], json!({"by": "barge/9"}));
    assert_eq!(
        record["target"]["future_target"],
        json!({"note": "local file"})
    );
    assert_eq!(record["prior"]["future_prior"], json!({"note": "in place"}));
    assert_eq!(
        record["applied"]["future_applied"],
        json!({"actor": "operator"})
    );

    // Forward compatibility for `scratch-defaults.json`: unknown fields survive updates.
    let defaults_path = fixture.barge.state_dir().join("scratch-defaults.json");
    write_json(
        &defaults_path,
        &json!({
            "schema": "barge.scratch-defaults/1",
            "volume": "Builds",
            "ttl_s": 3600,
            "future_flag": {"enabled": true}
        }),
    );
    let mut loaded = fixture.barge.scratch_defaults().unwrap().unwrap();
    loaded.ttl_s = Some(7200);
    fixture.barge.set_scratch_defaults(loaded).unwrap();
    let updated = read_json(&defaults_path);
    assert_eq!(updated["ttl_s"], 7200);
    assert_eq!(updated["future_flag"], json!({"enabled": true}));
}
