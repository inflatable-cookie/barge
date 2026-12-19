#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::env::consts::{ARCH, OS};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use barge::container::{ContainerClass, ContainerLeaseOutcome, ContainerLeaseRequest};
use barge::run::{
    read_git_relay_policy, AreaUse, CandidateStatus, Capabilities, DenyReason, DisplayUnavailable,
    Fallback, GitRelayPolicy, LogRef, MachineEndReason, MachineLease, Platform, PlatformConstraint,
    Resolution, RunOutcome, RunOwner, RunPreview, RunRequest, RunResult, RunSource, RunSourceMode,
    Waiting,
};
use barge::ErrorKind;
use serde_json::{json, Value};

use common::Fixture;

const PROFILE: &str = "test-container";
const CONTAINER_OS: &str = if cfg!(target_os = "linux") {
    "macos"
} else {
    "linux"
};

fn request(fixture: &Fixture, platform: PlatformConstraint) -> RunRequest {
    RunRequest {
        platform,
        needs: Capabilities::default(),
        image: None,
        version: Default::default(),
        prepare: None,
        command_offline: false,
        source: RunSource {
            repo: "https://example.test/project.git".to_owned(),
            base: "base".to_owned(),
            tree: "tree".to_owned(),
            bundle: Some(PathBuf::from("source.bundle")),
            archive: None,
            patch: None,
        },
        command: vec!["check".to_owned()],
        cwd: None,
        env: Default::default(),
        env_place_defaults: Default::default(),
        budget: Duration::from_secs(30),
        fallback: Fallback::LocalAllowed,
        container_project: None,
        owner: RunOwner::Checkout(fixture.home.clone()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        submodules: None,
    }
}

fn declare_target(fixture: &Fixture, platforms: &[String]) {
    let state = fixture.barge.state_dir();
    fs::write(
        state.join("run-targets.json"),
        json!({ "local_container": [{ "profile": PROFILE, "platforms": platforms }] }).to_string(),
    )
    .unwrap();
}

fn declare_profile(fixture: &Fixture) {
    fs::write(
        fixture.barge.state_dir().join("container-profiles.json"),
        json!({ "profiles": [{ "name": PROFILE, "max": 1 }] }).to_string(),
    )
    .unwrap();
}

fn resolve(fixture: &Fixture, request: &RunRequest) -> Resolution {
    fixture
        .barge
        .run_resolve(request, None, &mut |event| {
            panic!("unexpected wait: {event:?}")
        })
        .unwrap()
}

fn declare_remotes(fixture: &Fixture, targets: &[Value]) {
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "remote": targets,
            "local_container": [{ "profile": PROFILE, "platforms": [format!("{CONTAINER_OS}-any")] }]
        })
        .to_string(),
    )
    .unwrap();
}

fn remote(machine: &str, max: u32) -> Value {
    json!({"machine": machine, "platform": format!("{CONTAINER_OS}-amd64"), "max": max})
}

fn machine_lease(resolution: Resolution) -> MachineLease {
    let Resolution::Remote { lease, .. } = resolution else {
        panic!("expected a machine lease, got {resolution:?}");
    };
    lease
}

#[test]
fn remote_precedes_native_and_container() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    declare_profile(&fixture);

    for platform in [
        PlatformConstraint::Any,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "x86_64".to_owned(),
        },
    ] {
        let requested = request(&fixture, platform);
        assert!(
            matches!(fixture.barge.run_preview(&requested).unwrap(), RunPreview::Remote { ref machine, .. } if machine == "build-pc")
        );
        assert!(fixture.barge.machine_status().unwrap().leases.is_empty());
        let lease = machine_lease(resolve(&fixture, &requested));
        assert_eq!((lease.machine(), lease.slot()), ("build-pc", 0));
        assert!(lease.is_held());
        fixture.barge.machine_return(lease.id()).unwrap();
    }
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn local_only_uses_native_even_when_a_remote_machine_is_free() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::LocalOnly;

    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::LocalNative { .. }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::LocalNative { .. }
    ));
    assert!(fixture.barge.machine_status().unwrap().leases.is_empty());
}

#[test]
fn local_only_denies_without_reserving_a_matching_remote_machine() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let mut requested = request(
        &fixture,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "x86_64".to_owned(),
        },
    );
    requested.fallback = Fallback::LocalOnly;

    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::Denied {
            reason: DenyReason::NoMatchingPlatform,
            ..
        }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::NoMatchingPlatform,
            ..
        }
    ));
    assert!(fixture.barge.machine_status().unwrap().leases.is_empty());
}

#[test]
fn warm_slots_win_over_earlier_cold_slots_and_machines() {
    let fixture = Fixture::new();
    let barge = &fixture.barge;
    declare_remotes(&fixture, &[remote("first", 2), remote("second", 1)]);
    let requested = request(&fixture, PlatformConstraint::Any);
    let mut other = requested.clone();
    other.source.repo = "https://example.test/other.git".to_owned();

    let first = machine_lease(resolve(&fixture, &other));
    let second = machine_lease(resolve(&fixture, &requested));
    let third = machine_lease(resolve(&fixture, &other));
    assert_eq!((first.machine(), first.slot()), ("first", 0));
    assert_eq!((second.machine(), second.slot()), ("first", 1));
    assert_eq!((third.machine(), third.slot()), ("second", 0));
    for lease in [first, second, third] {
        barge.machine_return(lease.id()).unwrap();
    }

    let warm = machine_lease(resolve(&fixture, &requested));
    assert_eq!((warm.machine(), warm.slot()), ("first", 1));
    barge.machine_hold("first", None).unwrap();
    let warm_elsewhere = machine_lease(resolve(&fixture, &requested));
    assert_eq!(
        (warm_elsewhere.machine(), warm_elsewhere.slot()),
        ("second", 0)
    );
    barge.machine_return(warm_elsewhere.id()).unwrap();
    barge.machine_return(warm.id()).unwrap();
    barge.machine_release("first").unwrap();

    assert!(
        matches!(barge.run_preview(&other).unwrap(), RunPreview::Remote { ref machine, .. } if machine == "first")
    );
    // Free slot 0 on the first machine is cold for this repo. Occupy its
    // warm slot so the second machine's warm slot should win.
    let busy = machine_lease(resolve(&fixture, &requested));
    assert_eq!((busy.machine(), busy.slot()), ("first", 1));
    let next = machine_lease(resolve(&fixture, &requested));
    assert_eq!((next.machine(), next.slot()), ("second", 0));
}

#[test]
fn concurrent_runs_compete_for_the_same_machine_capacity() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::RemoteOnly;
    let start = std::sync::Barrier::new(2);
    let attempt = || {
        start.wait();
        resolve(&fixture, &requested)
    };
    let (left, right) = std::thread::scope(|scope| {
        let first = scope.spawn(attempt);
        let second = attempt();
        (first.join().unwrap(), second)
    });
    assert!(matches!(
        (left, right),
        (
            Resolution::Remote { .. },
            Resolution::Denied {
                reason: DenyReason::MachinesFull,
                ..
            }
        ) | (
            Resolution::Denied {
                reason: DenyReason::MachinesFull,
                ..
            },
            Resolution::Remote { .. }
        )
    ));
    assert_eq!(fixture.barge.machine_status().unwrap().leases.len(), 1);
}

#[test]
fn a_full_machine_reports_waiting_and_reuses_a_returned_slot() {
    let fixture = Fixture::new();
    let barge = &fixture.barge;
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    // A platform the host does not match, so the wait applies.
    let requested = request(
        &fixture,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "x86_64".to_owned(),
        },
    );
    let held = machine_lease(resolve(&fixture, &requested));
    let id = held.id().to_owned();
    let mut held = Some(held);
    let mut events = Vec::new();
    let next = barge
        .run_resolve(&requested, Some(Duration::from_secs(5)), &mut |event| {
            events.push(event);
            drop(held.take());
            barge.machine_return(&id).unwrap();
        })
        .unwrap();

    assert_eq!(
        events,
        [Waiting {
            machine_or_profile: "build-pc".to_owned(),
            position: 1
        }]
    );
    let next = machine_lease(next);
    assert_eq!(next.slot(), 0);
    assert_ne!(next.id(), id);
    barge.machine_return(&id).unwrap();
    assert_eq!(barge.machine_status().unwrap().leases[0].id, next.id());
}

#[test]
fn full_machines_fall_through_only_when_local_is_allowed() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    declare_profile(&fixture);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    let _held = machine_lease(resolve(&fixture, &requested));
    let wait = Duration::from_millis(45);
    let started = Instant::now();
    let resolution = fixture
        .barge
        .run_resolve(&requested, Some(wait), &mut |_| {})
        .unwrap();
    assert!(
        started.elapsed() < wait,
        "a matching host takes over without waiting"
    );
    assert!(matches!(resolution, Resolution::LocalNative { .. }));

    requested.platform = PlatformConstraint::Os(CONTAINER_OS.to_owned());
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::LocalContainer { .. }
    ));
    requested.fallback = Fallback::RemoteOnly;
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::MachinesFull,
            ..
        }
    ));
}

#[test]
fn operator_hold_skips_a_machine_and_preserves_its_lease() {
    let fixture = Fixture::new();
    let barge = &fixture.barge;
    declare_remotes(&fixture, &[remote("first", 2), remote("second", 1)]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::RemoteOnly;
    let existing = machine_lease(resolve(&fixture, &requested));
    barge
        .machine_hold("first", Some("gaming".to_owned()))
        .unwrap();
    let status = barge.machine_status().unwrap();
    assert_eq!(status.leases[0].id, existing.id());
    assert!(status.leases[0].ended.is_none());
    assert_eq!(status.holds[0].reason.as_deref(), Some("gaming"));
    let next = machine_lease(resolve(&fixture, &requested));
    assert_eq!(next.machine(), "second");
    barge.machine_hold("second", None).unwrap();
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::MachinesHeld,
            ..
        }
    ));
    barge.machine_release("first").unwrap();
    barge.machine_release("first").unwrap();
    assert_eq!(
        machine_lease(resolve(&fixture, &requested)).machine(),
        "first"
    );
}

#[test]
fn remote_capability_filter_checks_cores_memory_gpu_and_vram() {
    let fixture = Fixture::new();
    let mut target = remote("build-pc", 1);
    target["capabilities"] = json!({"cores": 16, "memory_gib": 30, "gpu": true, "vram_gib": 8});
    declare_remotes(&fixture, &[target.clone()]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::RemoteOnly;
    requested.needs.min_cores = Some(16);
    requested.needs.min_memory_bytes = Some(30 * common::GIB);
    requested.needs.gpu = true;
    requested.needs.min_vram_bytes = Some(8 * common::GIB);
    assert!(
        matches!(fixture.barge.run_preview(&requested).unwrap(), RunPreview::Remote { ref machine, .. } if machine == "build-pc")
    );

    for (name, value) in [
        ("cores", json!(15)),
        ("memory_gib", json!(29)),
        ("gpu", json!(false)),
        ("vram_gib", json!(7)),
    ] {
        let mut weaker = target.clone();
        weaker["capabilities"][name] = value;
        declare_remotes(&fixture, &[weaker]);
        assert!(
            matches!(
                resolve(&fixture, &requested),
                Resolution::Denied {
                    reason: DenyReason::UnmetCapability,
                    ..
                }
            ),
            "{name} must filter out the target"
        );
    }
}

#[test]
fn insufficient_remote_vram_is_explained_in_preview_and_resolution() {
    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "gpu-display", "platform": format!("{CONTAINER_OS}-amd64"), "max": 1,
            "capabilities": {"gpu": true, "vram_gib": 8, "display": true}
        })],
    );
    for display in [false, true] {
        let mut requested = request(&fixture, PlatformConstraint::Any);
        requested.fallback = Fallback::RemoteOnly;
        requested.needs.gpu = true;
        requested.needs.display = display;
        requested.needs.min_vram_bytes = Some(8 * common::GIB + 1);
        let RunPreview::Denied { candidates, .. } = fixture.barge.run_preview(&requested).unwrap()
        else {
            panic!("expected preview denial");
        };
        assert!(candidates
            .iter()
            .any(|c| c.target == "gpu-display" && c.note == "lacks vram"));
        let Resolution::Denied { candidates, .. } = resolve(&fixture, &requested) else {
            panic!("expected resolution denial");
        };
        assert!(candidates
            .iter()
            .any(|c| c.target == "gpu-display" && c.note == "lacks vram"));
    }
}

#[test]
fn machine_status_keeps_unknown_checkouts_and_reports_known_endings() {
    let fixture = Fixture::new();
    fixture.register();
    let barge = &fixture.barge;
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let checkout = fixture.mount.join("checkout");
    fs::create_dir(&checkout).unwrap();
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.owner = RunOwner::Checkout(checkout.clone());
    let lease = machine_lease(resolve(&fixture, &requested));
    let id = lease.id().to_owned();
    let active = barge.machine_status().unwrap();
    assert_eq!(active.leases[0].repo, requested.source.repo);
    assert_eq!(active.leases[0].owner, requested.owner);
    assert!(active.leases[0].ended.is_none());

    drop(lease);
    assert_eq!(
        barge.machine_status().unwrap().leases[0].ended,
        Some(MachineEndReason::HoldReleased)
    );
    fs::remove_dir(&checkout).unwrap();
    for identity in [None, Some(common::OTHER_UUID)] {
        fixture.os.set_uuid(&fixture.mount, identity);
        assert!(barge.machine_status().unwrap().leases[0].ended.is_none());
    }
    fixture.os.set_uuid(&fixture.mount, Some(common::UUID));
    assert_eq!(
        barge.machine_status().unwrap().leases[0].ended,
        Some(MachineEndReason::OwnerEnded)
    );
    barge.machine_return(&id).unwrap();
    barge.machine_return(&id).unwrap();
    assert!(barge.machine_status().unwrap().leases.is_empty());
}

#[test]
fn placement_reclaims_released_holds_and_preserves_warm_slots() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 2)]);
    let requested = request(&fixture, PlatformConstraint::Any);
    let mut other = requested.clone();
    other.source.repo = "other".to_owned();
    let cold = machine_lease(resolve(&fixture, &other));
    let warm = machine_lease(resolve(&fixture, &requested));
    let id = warm.id().to_owned();
    let hold = fixture
        .barge
        .state_dir()
        .join("machine-lease-holds")
        .join(format!("{id}.lock"));
    let mut child = Command::new("python3")
        .args(["-c", "import fcntl,sys; f=open(sys.argv[1]); fcntl.flock(f,fcntl.LOCK_SH); print('held',flush=True); sys.stdin.read()"])
        .arg(&hold).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready.trim(), "held");
    drop(warm);
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::LocalNative { .. }
    ));
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::Remote { .. }
    ));
    assert!(hold.exists(), "preview must not remove the hold");
    let cold_id = cold.id().to_owned();
    drop(cold);
    let next = machine_lease(resolve(&fixture, &requested));
    assert_eq!(next.slot(), 1);
    assert!(!hold.exists());
    assert!(!fixture
        .barge
        .state_dir()
        .join("machine-lease-holds")
        .join(format!("{cold_id}.lock"))
        .exists());
    fixture.barge.machine_return(next.id()).unwrap();
}

#[test]
fn placement_keeps_unknown_owner_and_held_ended_owner() {
    let fixture = Fixture::new();
    fixture.register();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let checkout = fixture.mount.join("checkout");
    fs::create_dir(&checkout).unwrap();
    let mut old = request(&fixture, PlatformConstraint::Any);
    old.owner = RunOwner::Checkout(checkout.clone());
    let lease = machine_lease(resolve(&fixture, &old));
    let id = lease.id().to_owned();
    fs::remove_dir(&checkout).unwrap();
    let requested = request(&fixture, PlatformConstraint::Any);
    assert_eq!(
        fixture.barge.machine_status().unwrap().leases[0].ended,
        Some(MachineEndReason::OwnerEnded)
    );
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::LocalNative { .. }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::LocalNative { .. }
    ));
    assert_eq!(fixture.barge.machine_status().unwrap().leases[0].id, id);
    drop(lease);
    fixture.os.set_uuid(&fixture.mount, None);
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::LocalNative { .. }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::LocalNative { .. }
    ));
    assert_eq!(fixture.barge.machine_status().unwrap().leases[0].id, id);
    fixture.os.set_uuid(&fixture.mount, Some(common::UUID));
    let next = machine_lease(resolve(&fixture, &requested));
    assert_ne!(next.id(), id);
    fixture.barge.machine_return(next.id()).unwrap();
}

#[test]
fn native_matches_exact_os_and_any_without_a_targets_file() {
    let fixture = Fixture::new();
    for platform in [
        PlatformConstraint::Exact {
            os: OS.to_owned(),
            arch: ARCH.to_owned(),
        },
        PlatformConstraint::Os(OS.to_owned()),
        PlatformConstraint::Any,
    ] {
        let mut requested = request(&fixture, platform);
        requested.needs.min_cores = Some(1);
        requested.needs.min_memory_bytes = Some(1);
        assert!(matches!(
            resolve(&fixture, &requested),
            Resolution::LocalNative { .. }
        ));
    }
    for platform in [
        PlatformConstraint::Exact {
            os: OS.to_owned(),
            arch: "other_arch".to_owned(),
        },
        PlatformConstraint::Os(CONTAINER_OS.to_owned()),
    ] {
        assert!(matches!(
            resolve(&fixture, &request(&fixture, platform)),
            Resolution::Denied {
                reason: DenyReason::NoMatchingPlatform,
                ..
            }
        ));
    }
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn native_denies_unmet_core_memory_gpu_and_vram_needs() {
    let fixture = Fixture::new();
    for set_need in [
        (|needs: &mut Capabilities| needs.min_cores = Some(u32::MAX)) as fn(&mut Capabilities),
        |needs| needs.min_memory_bytes = Some(u64::MAX),
        |needs| needs.gpu = true,
        |needs| needs.min_vram_bytes = Some(1),
    ] {
        let mut requested = request(&fixture, PlatformConstraint::Any);
        set_need(&mut requested.needs);
        assert!(
            matches!(
                resolve(&fixture, &requested),
                Resolution::Denied {
                    reason: DenyReason::UnmetCapability,
                    ..
                }
            ),
            "{:?}",
            requested.needs
        );
    }
}

#[test]
fn remote_only_denies_even_a_native_match() {
    let fixture = Fixture::new();
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::RemoteOnly;
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::FallbackForbidden,
            ..
        }
    ));
}

#[test]
fn container_takes_a_worker_lease_for_each_run_and_reports_a_full_profile() {
    let fixture = Fixture::new();
    declare_target(&fixture, &[format!("{CONTAINER_OS}-arm64")]);
    declare_profile(&fixture);
    let requested = request(
        &fixture,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "aarch64".to_owned(),
        },
    );
    let Resolution::LocalContainer { lease, .. } = resolve(&fixture, &requested) else {
        panic!("expected a container lease");
    };
    assert!(lease.is_held());
    assert_eq!(lease.profile(), PROFILE);
    assert_eq!(
        fixture.barge.container_status().unwrap()[0].owner,
        requested.owner
    );

    let wait = Duration::from_millis(45);
    let started = Instant::now();
    let mut events = Vec::new();
    let resolution = fixture
        .barge
        .run_resolve(&requested, Some(wait), &mut |event| events.push(event))
        .unwrap();
    assert!(matches!(resolution,
        Resolution::Denied { reason: DenyReason::ProfileFull { profile, .. }, .. }
        if profile == PROFILE
    ));
    assert!(started.elapsed() >= wait);
    assert_eq!(
        events,
        [Waiting {
            machine_or_profile: PROFILE.to_owned(),
            position: 1
        }]
    );

    let mut returned = false;
    let next = fixture
        .barge
        .run_resolve(&requested, Some(Duration::from_secs(5)), &mut |_| {
            fixture.barge.container_return(lease.id()).unwrap();
            returned = true;
        })
        .unwrap();
    let Resolution::LocalContainer { lease: next, .. } = next else {
        panic!("expected a lease after the slot was returned");
    };
    assert!(returned);
    assert_ne!(next.id(), lease.id());
    assert_ne!(next.project(), lease.project());
    assert!(next.is_held());
    fixture.barge.container_return(next.id()).unwrap();
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn container_project_reuses_the_callers_existing_lease() {
    let fixture = Fixture::new();
    declare_target(&fixture, &[format!("{CONTAINER_OS}-x86_64")]);
    declare_profile(&fixture);
    let mut requested = request(
        &fixture,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "x86_64".to_owned(),
        },
    );
    requested.container_project = Some("effigy-checkout".to_owned());

    let Resolution::LocalContainer { lease: first, .. } = resolve(&fixture, &requested) else {
        panic!("expected a container lease");
    };
    let Resolution::LocalContainer { lease: adopted, .. } = resolve(&fixture, &requested) else {
        panic!("expected the matching lease to be adopted");
    };
    assert_eq!(adopted.id(), first.id());
    assert_eq!(adopted.project(), "effigy-checkout");
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);

    let other_owner = fixture.temp.folder("other-owner").unwrap();
    let mut other = requested.clone();
    other.owner = RunOwner::Checkout(other_owner);
    assert_eq!(
        fixture
            .barge
            .run_resolve(&other, None, &mut |_| {})
            .unwrap_err()
            .kind(),
        ErrorKind::Refused
    );
    drop(adopted);
    drop(first);
    fixture
        .barge
        .container_return(&fixture.barge.container_status().unwrap()[0].id)
        .unwrap();
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn adopting_a_detached_container_lease_preserves_its_lifecycle() {
    let fixture = Fixture::new();
    declare_target(&fixture, &[format!("{CONTAINER_OS}-x86_64")]);
    declare_profile(&fixture);
    let project = "effigy-checkout";
    let mut requested = request(
        &fixture,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "x86_64".to_owned(),
        },
    );
    requested.container_project = Some(project.to_owned());

    let ContainerLeaseOutcome::Leased(detached) = fixture
        .barge
        .container_lease(&ContainerLeaseRequest {
            profile: PROFILE.to_owned(),
            project: project.to_owned(),
            owner: requested.owner.clone(),
            class: ContainerClass::Worker,
            hold: false,
            wait: None,
        })
        .unwrap()
    else {
        panic!("expected a detached worker lease");
    };
    let id = detached.id().to_owned();
    assert!(!detached.is_held());
    assert_eq!(fixture.barge.container_status().unwrap()[0].ended, None);

    let Resolution::LocalContainer { lease: adopted, .. } = resolve(&fixture, &requested) else {
        panic!("expected the detached lease to be adopted");
    };
    assert_eq!(adopted.id(), id);
    assert!(adopted.is_held());
    assert_eq!(fixture.barge.container_status().unwrap()[0].ended, None);
    drop(adopted);
    assert_eq!(fixture.barge.container_status().unwrap()[0].ended, None);

    let Resolution::LocalContainer {
        lease: repeated, ..
    } = resolve(&fixture, &requested)
    else {
        panic!("expected the retained lease to remain reusable");
    };
    assert_eq!(repeated.id(), id);
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);
    assert_eq!(fixture.barge.container_status().unwrap()[0].ended, None);
    drop(repeated);
    drop(detached);
    fixture.barge.container_return(&id).unwrap();

    requested.container_project = Some(String::new());
    assert_eq!(
        fixture
            .barge
            .run_resolve(&requested, None, &mut |_| {})
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );
}

#[test]
fn container_leases_accept_cpu_and_memory_minimums() {
    let fixture = Fixture::new();
    declare_target(&fixture, &[format!("{CONTAINER_OS}-any")]);
    declare_profile(&fixture);
    let mut requested = request(&fixture, PlatformConstraint::Os(CONTAINER_OS.to_owned()));
    requested.needs.min_cores = Some(1);
    requested.needs.min_memory_bytes = Some(common::GIB);

    let Resolution::LocalContainer { lease, .. } = resolve(&fixture, &requested) else {
        panic!("expected a container lease for a request with CPU and memory minimums");
    };
    assert_eq!(lease.profile(), PROFILE);
    assert!(lease.is_held());
    fixture.barge.container_return(lease.id()).unwrap();
}

#[test]
fn os_only_container_target_needs_a_managed_profile_and_proves_no_architecture() {
    let fixture = Fixture::new();
    declare_target(&fixture, &[format!("{CONTAINER_OS}-any")]);
    let mut requested = request(&fixture, PlatformConstraint::Os(CONTAINER_OS.to_owned()));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::NoMatchingPlatform,
            ..
        }
    ));
    declare_profile(&fixture);
    let Resolution::LocalContainer { lease, .. } = resolve(&fixture, &requested) else {
        panic!("expected a lease for an OS-only request");
    };
    fixture.barge.container_return(lease.id()).unwrap();
    for (gpu, min_vram_bytes) in [(true, None), (false, Some(1))] {
        requested.needs.gpu = gpu;
        requested.needs.min_vram_bytes = min_vram_bytes;
        assert!(matches!(
            resolve(&fixture, &requested),
            Resolution::Denied {
                reason: DenyReason::UnmetCapability,
                ..
            }
        ));
    }
    requested.platform = PlatformConstraint::Exact {
        os: CONTAINER_OS.to_owned(),
        arch: "aarch64".to_owned(),
    };
    requested.needs = Capabilities::default();
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::NoMatchingPlatform,
            ..
        }
    ));
}

#[test]
fn malformed_targets_fail_closed_when_they_are_needed() {
    let fixture = Fixture::new();
    declare_target(&fixture, &["linx-any".to_owned()]);
    let requested = request(&fixture, PlatformConstraint::Os(CONTAINER_OS.to_owned()));
    let error = fixture
        .barge
        .run_resolve(&requested, None, &mut |_| {})
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownState);
    assert!(error.message().contains("run-targets.json"));
}

#[test]
fn git_relay_repos_are_read_and_must_name_a_host_and_repository() {
    let fixture = Fixture::new();
    let declare = |repo: &str| {
        let mut target = remote("build-pc", 1);
        target["git_relay"] = json!({ "repos": [repo] });
        declare_remotes(&fixture, &[target]);
        barge::run::read_git_relay_policy(fixture.barge.state_dir(), "build-pc")
    };
    let policy = declare("github.com/owner/private-dep").unwrap().unwrap();
    assert!(matches!(
        policy,
        barge::run::GitRelayPolicy::Configured { repos, .. }
            if repos == ["github.com/owner/private-dep"]
    ));
    for refused in [
        "github.com",
        "github.com/",
        "https://github.com/owner/repo",
        "github.com/owner/../other",
        "github.com/owner/repo?ref=main",
    ] {
        let error = declare(refused).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownState, "{refused}");
    }
}

#[test]
fn duplicate_remote_machine_ids_cannot_declare_separate_capacity() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1), remote("build-pc", 2)]);
    let error = fixture
        .barge
        .run_preview(&request(&fixture, PlatformConstraint::Any))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownState);
    assert!(error.message().contains("declared twice"));
}

#[test]
fn local_result_round_trips_as_a_signalled_run() {
    let result = RunResult {
        machine: "local".to_owned(),
        platform: Platform {
            os: OS.to_owned(),
            arch: ARCH.to_owned(),
        },
        repo: "https://example.test/project.git".to_owned(),
        base: "base".to_owned(),
        patch_digest: Some("patch-digest".to_owned()),
        tree: "tree".to_owned(),
        toolchain: None,
        command: vec!["check".to_owned()],
        cwd: None,
        started_ms: 100,
        finished_ms: 200,
        waking_ms: None,
        failed_stage: None,
        outcome: RunOutcome::Signalled { signal: 15 },
        log: LogRef {
            digest: "log-digest".to_owned(),
            location: "/tmp/run.log".to_owned(),
        },
        area: Some(AreaUse {
            id: "area".to_owned(),
            bytes: 2048,
        }),
        outputs: Vec::new(),
        source_mode: Some(RunSourceMode::Bundle),
        image: None,
        mode: None,
        labels: Vec::new(),
    };
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(
        json["outcome"],
        serde_json::json!({ "kind": "signalled", "signal": 15 })
    );
    assert_eq!(json["source_mode"], "bundle");
    assert_eq!(serde_json::from_value::<RunResult>(json).unwrap(), result);
}

#[test]
fn display_prefers_remote_and_falls_back_to_host() {
    use barge::run::{DisplayLock, LockState};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    fs::write(fixture.barge.state_dir().join("run-targets.json"), json!({"host":{"display":true}, "remote":[{"machine":"display-vm","platform":format!("{OS}-{ARCH}"),"max":1,"capabilities":{"display":true}}]}).to_string()).unwrap();
    let mut req = request(&fixture, PlatformConstraint::Any);
    req.needs.display = true;
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_display(&req, &Unlocked)
            .unwrap(),
        RunPreview::Remote { .. }
    ));
    let lease = match fixture
        .barge
        .run_resolve_with_display(&req, None, &mut |_| {}, &Unlocked)
        .unwrap()
    {
        Resolution::Remote { lease, .. } => lease,
        other => panic!("expected remote: {other:?}"),
    };
    let wait = Duration::from_millis(50);
    let start = Instant::now();
    let host = fixture
        .barge
        .run_resolve_with_display(&req, Some(wait), &mut |_| {}, &Unlocked)
        .unwrap();
    assert!(start.elapsed() >= wait);
    let Resolution::LocalDisplay { lease: host, .. } = host else {
        panic!("expected host fallback")
    };
    fixture.barge.machine_return(host.id()).unwrap();
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn sleeping_display_remote_wins_over_free_host() {
    use barge::run::{DisplayLock, LockState, RemoteLiveState};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    fs::write(fixture.barge.state_dir().join("run-targets.json"), json!({"host":{"display":true},"remote":[{"machine":"display-vm","platform":format!("{OS}-{ARCH}"),"max":1,"capabilities":{"display":true}}]}).to_string()).unwrap();
    let mut req = request(&fixture, PlatformConstraint::Any);
    req.needs.display = true;
    let probe = MapProbe::from_entries([("display-vm", RemoteLiveState::Asleep)]);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with(&req, &Unlocked, &probe)
            .unwrap(),
        RunPreview::Remote { .. }
    ));
    let Resolution::Remote { lease, .. } = fixture
        .barge
        .run_resolve_with(&req, None, &mut |_| {}, &Unlocked, &probe)
        .unwrap()
    else {
        panic!("expected sleeping remote")
    };
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn filtered_display_remote_falls_back_to_host() {
    use barge::run::{DisplayLock, LockState, RemoteLiveState, RemoteLoad};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    fs::write(fixture.barge.state_dir().join("run-targets.json"), json!({"host":{"display":true},"remote":[{"machine":"display-vm","platform":format!("{OS}-{ARCH}"),"max":1,"capabilities":{"display":true}}]}).to_string()).unwrap();
    let mut req = request(&fixture, PlatformConstraint::Any);
    req.needs.display = true;
    let probe = MapProbe::from_entries([(
        "display-vm",
        RemoteLiveState::Awake {
            load: Some(RemoteLoad {
                user_active: Some(true),
                ..Default::default()
            }),
            labels: vec![],
            run_capabilities: vec![],
            run_images: Vec::new(),
            native_refusal: None,
        },
    )]);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with(&req, &Unlocked, &probe)
            .unwrap(),
        RunPreview::LocalDisplay { .. }
    ));
    let Resolution::LocalDisplay { lease, .. } = fixture
        .barge
        .run_resolve_with(
            &req,
            Some(Duration::from_secs(1)),
            &mut |_| {},
            &Unlocked,
            &probe,
        )
        .unwrap()
    else {
        panic!("expected host")
    };
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn host_gpu_declaration_controls_native_and_display_runs() {
    use barge::run::{DisplayLock, LockState};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    let write = |gpu: bool| {
        fs::write(fixture.barge.state_dir().join("run-targets.json"), json!({"host":{"display":true,"gpu":gpu,"vram_gib":8},"remote":[{"machine":"display-vm","platform":format!("{OS}-{ARCH}"),"max":1,"capabilities":{"display":true}}]}).to_string()).unwrap()
    };
    let mut req = request(&fixture, PlatformConstraint::Any);
    req.needs.display = true;
    req.needs.gpu = true;
    write(false);
    let denied = fixture
        .barge
        .run_preview_with_display(&req, &Unlocked)
        .unwrap();
    let RunPreview::Denied { candidates, .. } = denied else {
        panic!("expected denial")
    };
    assert!(candidates
        .iter()
        .any(|c| c.target == "host" && c.note.contains("gpu not declared")));
    assert!(candidates
        .iter()
        .any(|c| c.target == "display-vm" && c.note.contains("lacks gpu")));
    write(true);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_display(&req, &Unlocked)
            .unwrap(),
        RunPreview::LocalDisplay { .. }
    ));
    let Resolution::LocalDisplay { lease, .. } = fixture
        .barge
        .run_resolve_with_display(&req, None, &mut |_| {}, &Unlocked)
        .unwrap()
    else {
        panic!("expected host")
    };
    fixture.barge.machine_return(lease.id()).unwrap();
    req.needs.display = false;
    assert!(matches!(
        fixture.barge.run_preview(&req).unwrap(),
        RunPreview::LocalNative { .. }
    ));
    req.needs.min_vram_bytes = Some(9 * 1024 * 1024 * 1024);
    assert!(matches!(
        fixture.barge.run_preview(&req).unwrap(),
        RunPreview::Denied { .. }
    ));
}

#[test]
fn remote_platform_need_merges_into_request_fallback() {
    let fixture = Fixture::new();
    let mut value = serde_json::to_value(request(&fixture, PlatformConstraint::Any)).unwrap();
    value["platform"] = json!("any+display+remote");
    let parsed: RunRequest = serde_json::from_value(value).unwrap();
    assert_eq!(parsed.fallback, Fallback::RemoteOnly);
    assert!(parsed.needs.display);
    let mut req = request(&fixture, PlatformConstraint::Any);
    req.set_platform(barge::run::PlatformRequirement::parse("any+remote").unwrap());
    assert_eq!(req.fallback, Fallback::RemoteOnly);
}

#[test]
fn host_display_reclaims_a_released_lease_at_placement() {
    use barge::run::{DisplayLock, LockState};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        r#"{"host":{"display":true}}"#,
    )
    .unwrap();
    let mut requested = request(&fixture, PlatformConstraint::Local);
    requested.needs.display = true;
    let Resolution::LocalDisplay { lease, .. } = fixture
        .barge
        .run_resolve_with_display(&requested, None, &mut |_| {}, &Unlocked)
        .unwrap()
    else {
        panic!("expected display lease")
    };
    let old_id = lease.id().to_owned();
    let hold = fixture
        .barge
        .state_dir()
        .join("machine-lease-holds")
        .join(format!("{old_id}.lock"));
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_display(&requested, &Unlocked)
            .unwrap(),
        RunPreview::Denied { .. }
    ));
    drop(lease);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_display(&requested, &Unlocked)
            .unwrap(),
        RunPreview::LocalDisplay { .. }
    ));
    assert!(hold.exists());
    let Resolution::LocalDisplay { lease, .. } = fixture
        .barge
        .run_resolve_with_display(&requested, None, &mut |_| {}, &Unlocked)
        .unwrap()
    else {
        panic!("expected reclaimed display")
    };
    assert!(!hold.exists());
    assert_ne!(lease.id(), old_id);
    fixture.barge.machine_return(lease.id()).unwrap();
}

/// The barge#298 failure, deterministically: another thread's spawn forks a
/// child while the display lease is held, and that child sits pre-exec —
/// holding a copy of every descriptor, the lease hold included — while the
/// lease is dropped. The preview right after the drop must already see the
/// host free; a close-only release leaves the inherited copy keeping the
/// lease held until the child execs.
#[test]
fn a_display_lease_dropped_while_a_spawned_child_is_pre_exec_frees_the_host() {
    use barge::run::{DisplayLock, LockState};
    use std::io::{Read, Write};
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        r#"{"host":{"display":true}}"#,
    )
    .unwrap();
    let mut requested = request(&fixture, PlatformConstraint::Local);
    requested.needs.display = true;
    let Resolution::LocalDisplay { lease, .. } = fixture
        .barge
        .run_resolve_with_display(&requested, None, &mut |_| {}, &Unlocked)
        .unwrap()
    else {
        panic!("expected display lease")
    };

    // Fork a child that pauses before exec until released below. It keeps a
    // copy of the lease hold descriptor for exactly that window. The spawn
    // runs on its own thread: `Command::spawn` blocks reading the exec-error
    // pipe until the child execs, so spawning here would deadlock against
    // the release below.
    let (mut forked, forked_writer) = std::io::pipe().unwrap();
    let (go_reader, mut go) = std::io::pipe().unwrap();
    let (spawned_tx, spawned_rx) = std::sync::mpsc::channel();
    let spawner = std::thread::spawn(move || {
        let mut command = std::process::Command::new("true");
        // SAFETY: the hook calls only `write` and `read` on descriptors it
        // owns, with pointers to one-byte arrays that live across each call.
        // Both are async-signal-safe, and the hook allocates nothing.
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

    drop(lease);
    let preview = fixture
        .barge
        .run_preview_with_display(&requested, &Unlocked)
        .unwrap();
    // Release the paused child before asserting, so a failure cannot hang.
    go.write_all(b"g").unwrap();
    spawned_rx.recv().unwrap();
    assert!(spawner.join().unwrap().success());

    assert!(
        matches!(preview, RunPreview::LocalDisplay { .. }),
        "preview after the drop, while a pre-exec child holds the descriptor: {preview:?}"
    );
}

#[test]
fn concurrent_display_reservations_share_one_host_slot() {
    use barge::run::{DisplayLock, LockState};
    use std::sync::{Arc, Barrier};
    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        r#"{"host":{"display":true}}"#,
    )
    .unwrap();
    let mut request = request(&fixture, PlatformConstraint::Any);
    request.needs.display = true;
    let barrier = Arc::new(Barrier::new(2));
    let resolutions = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let barrier = barrier.clone();
                let barge = fixture.barge.clone();
                let request = &request;
                scope.spawn(move || {
                    barrier.wait();
                    barge
                        .run_resolve_with_display(request, None, &mut |_| {}, &Unlocked)
                        .unwrap()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        resolutions
            .iter()
            .filter(|result| matches!(result, Resolution::LocalDisplay { .. }))
            .count(),
        1
    );
    assert_eq!(
        resolutions
            .iter()
            .filter(|result| matches!(
                result,
                Resolution::Denied {
                    reason: DenyReason::NoDisplayAvailable {
                        detail: barge::run::DisplayUnavailable::HostBusy
                    },
                    ..
                }
            ))
            .count(),
        1
    );
    for result in resolutions {
        if let Resolution::LocalDisplay { lease, .. } = result {
            fixture.barge.machine_return(lease.id()).unwrap();
        }
    }
}

#[test]
fn local_runs_native_without_reading_targets_or_taking_a_lease() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let requested = request(&fixture, PlatformConstraint::Local);

    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::LocalNative { .. }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::LocalNative { .. }
    ));
    assert!(fixture.barge.machine_status().unwrap().leases.is_empty());
}

#[test]
fn local_with_remote_only_is_forbidden() {
    let fixture = Fixture::new();
    let mut requested = request(&fixture, PlatformConstraint::Local);
    requested.fallback = Fallback::RemoteOnly;

    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::Denied {
            reason: DenyReason::FallbackForbidden,
            ..
        }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::FallbackForbidden,
            ..
        }
    ));
}

#[test]
fn any_takes_a_free_remote_over_the_host() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let requested = request(&fixture, PlatformConstraint::Any);

    let lease = machine_lease(resolve(&fixture, &requested));
    assert_eq!(lease.machine(), "build-pc");
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn any_takes_the_host_at_once_when_the_only_remote_is_leased_elsewhere() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let requested = request(&fixture, PlatformConstraint::Any);
    let _held = machine_lease(resolve(&fixture, &requested));

    let wait = Duration::from_secs(5);
    let started = Instant::now();
    let resolution = fixture
        .barge
        .run_resolve(&requested, Some(wait), &mut |event| {
            panic!("unexpected wait: {event:?}")
        })
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(resolution, Resolution::LocalNative { .. }));
}

#[test]
fn a_busy_machine_still_makes_a_non_host_platform_wait() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let requested = request(
        &fixture,
        PlatformConstraint::Exact {
            os: CONTAINER_OS.to_owned(),
            arch: "x86_64".to_owned(),
        },
    );
    let _held = machine_lease(resolve(&fixture, &requested));

    let wait = Duration::from_millis(45);
    let started = Instant::now();
    let resolution = fixture
        .barge
        .run_resolve(&requested, Some(wait), &mut |_| {})
        .unwrap();
    assert!(started.elapsed() >= wait);
    assert!(matches!(
        resolution,
        Resolution::Denied {
            reason: DenyReason::MachinesFull,
            ..
        }
    ));
}

#[test]
fn remote_only_never_falls_back_to_a_busy_host() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    let _held = machine_lease(resolve(&fixture, &requested));
    requested.fallback = Fallback::RemoteOnly;

    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::MachinesFull,
            ..
        }
    ));
}

#[test]
fn string_platforms_parse_in_requests_and_targets() {
    let fixture = Fixture::new();
    let request: RunRequest = serde_json::from_value(json!({
        "platform": "any",
        "source": {"repo": "r", "base": "b", "tree": "t", "bundle": null, "patch": null},
        "command": ["check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "local_allowed",
        "owner": serde_json::to_value(RunOwner::Checkout(fixture.home.clone())).unwrap(),
    }))
    .unwrap();
    assert_eq!(request.platform, PlatformConstraint::Any);

    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({"remote": [{"machine": "build-pc", "platform": "macos-arm64", "max": 1}]})
            .to_string(),
    )
    .unwrap();
    assert!(fixture.barge.run_preview(&request).is_ok());
}

#[test]
fn display_only_remote_is_excluded_from_ordinary_runs_and_serves_display_runs() {
    use barge::run::{LockState, RemoteLiveState, RemoteStateProbe};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProbe(AtomicUsize);
    impl RemoteStateProbe for CountingProbe {
        fn probe(&self, _: &str) -> RemoteLiveState {
            self.0.fetch_add(1, Ordering::SeqCst);
            RemoteLiveState::Unknown
        }
    }

    struct LockedConsole;
    impl barge::run::DisplayLock for LockedConsole {
        fn lock_state(&self) -> LockState {
            LockState::Locked
        }
    }

    let fixture = Fixture::new();
    let target = json!({
        "machine": "display-vm",
        "platform": format!("{OS}-{ARCH}"),
        "max": 1,
        "display_only": true,
        "capabilities": {"display": true}
    });
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({"host": {"display": true}, "remote": [target]}).to_string(),
    )
    .unwrap();

    let ordinary = request(
        &fixture,
        PlatformConstraint::Exact {
            os: OS.to_owned(),
            arch: ARCH.to_owned(),
        },
    );
    let probe = CountingProbe(AtomicUsize::new(0));
    assert!(matches!(
        fixture
            .barge
            .run_resolve_with_probe(&ordinary, None, &mut |_| {}, &probe)
            .unwrap(),
        Resolution::LocalNative { .. }
    ));
    assert_eq!(probe.0.load(Ordering::SeqCst), 0);
    assert!(fixture.barge.machine_status().unwrap().leases.is_empty());

    let mut display = ordinary;
    display.needs.display = true;
    let (lease, candidates) = match fixture
        .barge
        .run_resolve_with_display(&display, None, &mut |_| {}, &LockedConsole)
        .unwrap()
    {
        Resolution::Remote {
            lease, candidates, ..
        } => (lease, candidates),
        other => panic!("expected the display remote while the host is locked: {other:?}"),
    };
    assert_eq!(lease.machine(), "display-vm");
    assert!(candidates.iter().any(|candidate| {
        candidate.target == "display-vm" && candidate.status == CandidateStatus::Selected
    }));
    assert!(!candidates.iter().any(|candidate| {
        candidate.status == CandidateStatus::Skipped
            && candidate.note.contains("needs a newer Barge")
    }));
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn unknown_remote_fields_skip_only_that_target_and_keep_resolution_notes() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "remote": [
                {"machine": "future-field", "platform": format!("{CONTAINER_OS}-amd64"), "max": 1, "future_flag": true},
                {"machine": "future-capability", "platform": format!("{CONTAINER_OS}-amd64"), "max": 1,
                 "capabilities": {"future": true}},
                {"machine": "future-relay-policy", "platform": format!("{CONTAINER_OS}-amd64"), "max": 1,
                 "git_relay": {"future_policy": true}},
                remote("current", 1)
            ]
        })
        .to_string(),
    )
    .unwrap();

    let preview = fixture
        .barge
        .run_preview(&request(
            &fixture,
            format!("{CONTAINER_OS}-amd64").parse().unwrap(),
        ))
        .unwrap();
    let RunPreview::Remote {
        machine,
        candidates,
        ..
    } = preview
    else {
        panic!("expected the compatible remote target, got {preview:?}");
    };
    assert_eq!(machine, "current");
    assert!(candidates.iter().any(|candidate| {
        candidate.target == "future-field"
            && candidate.status == CandidateStatus::Skipped
            && candidate.note == "run-targets field \"future_flag\" needs a newer Barge"
    }));
    assert!(candidates.iter().any(|candidate| {
        candidate.target == "future-capability"
            && candidate.status == CandidateStatus::Skipped
            && candidate.note == "run-targets field \"capabilities.future\" needs a newer Barge"
    }));
    assert!(candidates.iter().any(|candidate| {
        candidate.target == "future-relay-policy"
            && candidate.status == CandidateStatus::Skipped
            && candidate.note == "run-targets field \"git_relay.future_policy\" needs a newer Barge"
    }));
    assert_eq!(
        read_git_relay_policy(fixture.barge.state_dir(), "future-relay-policy").unwrap(),
        Some(GitRelayPolicy::Disabled)
    );
}

#[test]
fn unknown_git_relay_phase_is_rejected_even_for_skipped_targets() {
    for future_field in [false, true] {
        let fixture = Fixture::new();
        let mut target = remote("broken-relay", 1);
        target["git_relay"] = json!({"phases": ["prepare", "future-phase"]});
        if future_field {
            target["future_field"] = json!(true);
        }
        declare_remotes(&fixture, &[target, remote("current", 1)]);

        let error = fixture
            .barge
            .run_preview(&request(&fixture, PlatformConstraint::Any))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownState);
        assert!(
            error
                .to_string()
                .contains("machine \"broken-relay\" has an unknown git_relay phase"),
            "unexpected error with future_field={future_field}: {error}"
        );
    }
}

#[test]
fn skipped_remote_keeps_its_explicit_git_relay_deny_policy() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "remote": [
                {"machine": "future-deny", "platform": format!("{CONTAINER_OS}-amd64"), "max": 1,
                 "git_relay": false, "future_field": true},
                remote("current", 1)
            ]
        })
        .to_string(),
    )
    .unwrap();

    assert_eq!(
        read_git_relay_policy(fixture.barge.state_dir(), "future-deny").unwrap(),
        Some(GitRelayPolicy::Disabled)
    );

    let preview = fixture
        .barge
        .run_preview(&request(
            &fixture,
            format!("{CONTAINER_OS}-amd64").parse().unwrap(),
        ))
        .unwrap();
    let RunPreview::Remote {
        machine,
        candidates,
        ..
    } = preview
    else {
        panic!("expected the compatible remote target, got {preview:?}");
    };
    assert_eq!(machine, "current");
    assert!(candidates.iter().any(|candidate| {
        candidate.target == "future-deny" && candidate.status == CandidateStatus::Skipped
    }));
    assert!(!candidates.iter().any(|candidate| {
        candidate.target == "future-deny" && candidate.status != CandidateStatus::Skipped
    }));
}

#[test]
fn unknown_top_level_run_target_field_is_ignored() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "future_setting": {"enabled": true},
            "remote": [remote("current", 1)]
        })
        .to_string(),
    )
    .unwrap();

    assert!(matches!(
        fixture
            .barge
            .run_preview(&request(
                &fixture,
                format!("{CONTAINER_OS}-amd64").parse().unwrap(),
            ))
            .unwrap(),
        RunPreview::Remote { ref machine, .. } if machine == "current"
    ));
}

#[test]
fn unknown_host_field_disables_only_host_display() {
    use barge::run::LockState;

    struct LockedConsole;
    impl barge::run::DisplayLock for LockedConsole {
        fn lock_state(&self) -> LockState {
            LockState::Locked
        }
    }

    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({"host": {"display": true, "future_display": true}}).to_string(),
    )
    .unwrap();

    assert!(matches!(
        fixture
            .barge
            .run_preview(&request(
                &fixture,
                PlatformConstraint::Exact {
                    os: OS.to_owned(),
                    arch: ARCH.to_owned(),
                },
            ))
            .unwrap(),
        RunPreview::LocalNative { ref candidates, .. }
            if candidates.iter().any(|candidate| candidate.target == "host"
                && candidate.status == CandidateStatus::Selected)
    ));

    let mut display = request(
        &fixture,
        PlatformConstraint::Exact {
            os: OS.to_owned(),
            arch: ARCH.to_owned(),
        },
    );
    display.needs.display = true;
    let preview = fixture
        .barge
        .run_preview_with_display(&display, &LockedConsole)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Denied {
            reason: DenyReason::NoDisplayAvailable {
                detail: DisplayUnavailable::NoDisplayTarget
            },
            ref candidates,
            ..
        } if candidates.iter().any(|candidate| candidate.target == "host"
            && candidate.status == CandidateStatus::Skipped
            && candidate.note == "run-targets field \"future_display\" needs a newer Barge")
    ));
}

#[test]
fn unknown_local_container_field_skips_that_profile_and_keeps_notes() {
    let fixture = Fixture::new();
    declare_profile(&fixture);
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "local_container": [
                {"profile": "future-profile", "platforms": [format!("{CONTAINER_OS}-amd64")], "future": true},
                {"profile": PROFILE, "platforms": [format!("{CONTAINER_OS}-amd64")]}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let preview = fixture
        .barge
        .run_preview(&request(
            &fixture,
            format!("{CONTAINER_OS}-amd64").parse().unwrap(),
        ))
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::LocalContainer { ref profile, ref candidates, .. }
            if profile == PROFILE
                && candidates.iter().any(|candidate| candidate.target == "future-profile"
                    && candidate.status == CandidateStatus::Skipped
                    && candidate.note == "run-targets field \"future\" needs a newer Barge")
    ));
}

#[test]
fn malformed_known_run_target_field_still_fails_with_unknown_fields() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "remote": [{
                "machine": "broken",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": "one",
                "future_field": true
            }]
        })
        .to_string(),
    )
    .unwrap();

    let error = fixture
        .barge
        .run_preview(&request(
            &fixture,
            format!("{CONTAINER_OS}-amd64").parse().unwrap(),
        ))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownState);
}

#[test]
fn display_only_remote_requires_the_display_capability() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({"remote": [{
            "machine": "display-vm",
            "platform": format!("{OS}-{ARCH}"),
            "max": 1,
            "display_only": true
        }]})
        .to_string(),
    )
    .unwrap();

    let error = fixture
        .barge
        .run_preview(&request(&fixture, PlatformConstraint::Any))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownState);
    assert!(error.message().contains("capabilities.display: true"));
}

#[test]
fn local_with_a_display_need_considers_only_the_host_display() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let mut requested = request(&fixture, PlatformConstraint::Local);
    requested.needs.display = true;

    // The host display is not declared, so the free remote display target
    // must not be used.
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::Denied {
            reason: DenyReason::NoDisplayAvailable {
                detail: DisplayUnavailable::NoDisplayTarget,
            },
            ..
        }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::NoDisplayAvailable {
                detail: DisplayUnavailable::NoDisplayTarget
            },
            ..
        }
    ));
    assert!(fixture.barge.machine_status().unwrap().leases.is_empty());
}

#[test]
fn local_denies_needs_the_host_cannot_meet() {
    let fixture = Fixture::new();
    let mut requested = request(&fixture, PlatformConstraint::Local);
    requested.needs.gpu = true;

    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::Denied {
            reason: DenyReason::UnmetCapability,
            ..
        }
    ));
    assert!(matches!(
        resolve(&fixture, &requested),
        Resolution::Denied {
            reason: DenyReason::UnmetCapability,
            ..
        }
    ));
}

#[test]
fn an_omitted_request_platform_is_local() {
    let fixture = Fixture::new();
    let requested: RunRequest = serde_json::from_value(json!({
        "source": {"repo": "r", "base": "b", "tree": "t", "bundle": null, "patch": null},
        "command": ["check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "local_allowed",
        "owner": serde_json::to_value(RunOwner::Checkout(fixture.home.clone())).unwrap(),
    }))
    .unwrap();
    assert_eq!(requested.platform, PlatformConstraint::Local);
}

// --- Placement: live state, hard filters, ranking and explanations ---

struct MapProbe(std::collections::BTreeMap<String, barge::run::RemoteLiveState>);

impl MapProbe {
    fn from_entries(
        entries: impl IntoIterator<Item = (&'static str, barge::run::RemoteLiveState)>,
    ) -> Self {
        Self(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }
}

impl barge::run::RemoteStateProbe for MapProbe {
    fn probe(&self, machine: &str) -> barge::run::RemoteLiveState {
        self.0
            .get(machine)
            .cloned()
            .unwrap_or(barge::run::RemoteLiveState::Unknown)
    }
}

fn awake(load: barge::run::RemoteLoad) -> barge::run::RemoteLiveState {
    barge::run::RemoteLiveState::Awake {
        load: Some(load),
        labels: Vec::new(),
        run_capabilities: vec!["cwd".to_owned()],
        run_images: Vec::new(),
        native_refusal: None,
    }
}

#[test]
fn named_image_placement_requires_both_advertisements_and_excludes_local_targets() {
    use barge::run::RemoteLiveState;

    let fixture = Fixture::new();
    let awake = |capabilities: &[&str], images: &[&str]| RemoteLiveState::Awake {
        load: None,
        labels: Vec::new(),
        run_capabilities: capabilities.iter().map(|name| (*name).to_owned()).collect(),
        run_images: images.iter().map(|name| (*name).to_owned()).collect(),
        native_refusal: None,
    };
    let probe = MapProbe::from_entries([
        ("old", awake(&[], &["playwright"])),
        ("other-image", awake(&["images"], &["cuda"])),
        ("compatible", awake(&["images"], &["playwright"])),
        ("sleeping", RemoteLiveState::Asleep),
    ]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.image = Some("playwright".into());
    declare_remotes(
        &fixture,
        &[
            remote("old", 4),
            remote("other-image", 4),
            remote("compatible", 1),
        ],
    );

    let Resolution::Remote {
        lease, candidates, ..
    } = fixture
        .barge
        .run_resolve_with_probe(&requested, None, &mut |_| {}, &probe)
        .unwrap()
    else {
        panic!("expected a remote lease for the requested image");
    };
    assert_eq!(lease.machine(), "compatible");
    for (machine, message) in [
        ("old", "does not support named run images"),
        ("other-image", "does not advertise run image profile"),
    ] {
        assert!(
            candidates.iter().any(|candidate| {
                candidate.target == machine
                    && candidate.status == CandidateStatus::Skipped
                    && candidate.note.contains(message)
                    && candidate.note.contains("playwright")
            }),
            "{candidates:?}"
        );
    }

    declare_remotes(&fixture, &[remote("old", 4), remote("sleeping", 1)]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(preview, RunPreview::Remote { machine, .. } if machine == "sleeping"));
    let unprobed = fixture.barge.run_preview(&requested).unwrap();
    assert!(matches!(unprobed, RunPreview::Remote { .. }));

    declare_remotes(&fixture, &[remote("old", 4)]);
    let denied = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(denied, RunPreview::Denied { .. }));
    requested.image = None;
    let default = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(default, RunPreview::Remote { machine, .. } if machine == "old"));

    declare_target(&fixture, &[format!("{CONTAINER_OS}-any")]);
    declare_profile(&fixture);
    requested.platform = PlatformConstraint::Os(CONTAINER_OS.to_owned());
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::LocalContainer { .. }
    ));
    requested.image = Some("playwright".into());
    assert!(matches!(
        fixture.barge.run_preview(&requested).unwrap(),
        RunPreview::Denied { .. }
    ));
}

#[test]
fn placement_requires_every_label_even_for_display_runs() {
    use barge::run::{CandidateStatus, RemoteLiveState};

    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[
            json!({"machine": "partial", "platform": "macos-arm64", "max": 3, "capabilities": {"display": true}}),
            json!({"machine": "asleep", "platform": "macos-arm64", "max": 2, "capabilities": {"display": true}}),
            json!({"machine": "match", "platform": "macos-arm64", "max": 1, "capabilities": {"display": true}}),
        ],
    );
    let probe = MapProbe::from_entries([
        (
            "partial",
            RemoteLiveState::Awake {
                load: None,
                labels: vec!["Clang".into(), "fast".into()],
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
        ("asleep", RemoteLiveState::Asleep),
        (
            "match",
            RemoteLiveState::Awake {
                load: None,
                labels: vec!["fast".into(), "clang".into(), "extra".into()],
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.needs.labels = vec!["clang".into(), "fast".into()];
    let RunPreview::Remote {
        machine,
        candidates,
        ..
    } = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap()
    else {
        panic!("the target carrying both labels must be selected");
    };
    assert_eq!(machine, "match");
    for name in ["partial", "asleep"] {
        assert!(candidates.iter().any(|candidate| {
            candidate.target == name && candidate.status == CandidateStatus::Skipped
        }));
    }

    requested.needs.display = true;
    let Resolution::Remote { lease, .. } = fixture
        .barge
        .run_resolve_with_probe(&requested, None, &mut |_| {}, &probe)
        .unwrap()
    else {
        panic!("display requests must also check labels");
    };
    assert_eq!(lease.machine(), "match");
    fixture.barge.machine_return(lease.id()).unwrap();

    requested.needs.display = false;
    requested.needs.labels.push("missing".into());
    declare_profile(&fixture);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_probe(&requested, &probe)
            .unwrap(),
        RunPreview::Denied { .. }
    ));
}

#[test]
fn remote_below_memory_floor_is_skipped_and_host_is_used() {
    use barge::os::HostLoad;
    use barge::run::{CandidateStatus, RemoteLoad};

    let fixture = Fixture::new();
    fixture.os.set_host_load(HostLoad {
        mem_available_bytes: Some(9 * common::GIB),
        ..Default::default()
    });
    // 30 GiB / 2 slots / 2 = 7.5 GiB default floor.
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 16, "memory_gib": 30}
        })],
    );
    let requested = request(&fixture, PlatformConstraint::Any);

    // 5 GiB < 7.5 GiB floor -> skipped, falls back to host.
    let probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(5 * common::GIB),
            mem_total_bytes: Some(30 * common::GIB),
            ..Default::default()
        }),
    )]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));
    assert!(
        preview.why().contains("host:")
            && preview.why().contains("bazzite skipped")
            && preview.why().contains("low memory")
            && preview.why().contains("7.5 GiB floor")
            && preview.why().contains("host 9 GiB available"),
        "unexpected why: {}",
        preview.why()
    );
    assert!(preview
        .candidates()
        .iter()
        .any(|c| c.target == "bazzite" && c.status == CandidateStatus::Skipped));
    assert!(preview
        .candidates()
        .iter()
        .any(|c| c.target == "host" && c.status == CandidateStatus::Selected));

    let res = fixture
        .barge
        .run_resolve_with_probe(&requested, None, &mut |_| {}, &probe)
        .unwrap();
    assert!(matches!(res, Resolution::LocalNative { .. }));
    assert!(res.why().contains("bazzite skipped"));

    // Explicit min_available_gib override: 4 GiB floor allows 5 GiB available.
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 16, "memory_gib": 30},
            "min_available_gib": 4
        })],
    );
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "bazzite"
    ));
    assert_eq!(preview.why(), "bazzite: 2 of 2 free, 5 GiB available");
}

#[test]
fn remote_under_memory_pressure_is_skipped() {
    use barge::os::MemoryPressure;
    use barge::run::RemoteLoad;

    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 16, "memory_gib": 30}
        })],
    );
    let requested = request(&fixture, PlatformConstraint::Any);

    // Linux PSI >= 0.10 -> skipped.
    let psi_probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(20 * common::GIB),
            mem_pressure: Some(0.15),
            ..Default::default()
        }),
    )]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &psi_probe)
        .unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));
    assert!(
        preview.why().contains("memory pressure: 15%"),
        "unexpected why: {}",
        preview.why()
    );

    // macOS Warn pressure -> skipped.
    let warn_probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(20 * common::GIB),
            pressure_level: Some(MemoryPressure::Warn),
            ..Default::default()
        }),
    )]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &warn_probe)
        .unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));
    assert!(preview.why().contains("memory pressure: warn"));

    // PSI below 0.10 -> passes.
    let ok_probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(21 * common::GIB),
            mem_pressure: Some(0.09),
            ..Default::default()
        }),
    )]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &ok_probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "bazzite"
    ));
    assert_eq!(preview.why(), "bazzite: 2 of 2 free, 21 GiB available");
}

#[test]
fn user_active_skips_by_default_and_allows_when_configured() {
    use barge::run::RemoteLoad;

    let fixture = Fixture::new();
    let requested = request(&fixture, PlatformConstraint::Any);
    let probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(20 * common::GIB),
            user_active: Some(true),
            user_active_source: barge::run::UserActivitySource::IdleMonitor,
            ..Default::default()
        }),
    )]);

    // Default when_user_active is "skip".
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 16, "memory_gib": 30}
        })],
    );
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(preview, RunPreview::LocalNative { .. }));
    assert!(
        preview
            .why()
            .contains("bazzite skipped (user active, source: idle_monitor)"),
        "unexpected why: {}",
        preview.why()
    );

    // Unknown activity is not a hard filter, so the sleeping machine can be
    // used when its idle monitor cannot provide a reading.
    let unknown_activity = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(20 * common::GIB),
            user_active: None,
            user_active_source: barge::run::UserActivitySource::Unknown,
            ..Default::default()
        }),
    )]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &unknown_activity)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "bazzite"
    ));

    // Explicit when_user_active: "allow".
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 16, "memory_gib": 30},
            "when_user_active": "allow"
        })],
    );
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "bazzite"
    ));
}

#[test]
fn higher_headroom_and_lower_load_rank_remotes() {
    use barge::run::RemoteLoad;

    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[
            json!({
                "machine": "pc-a",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": 2,
                "capabilities": {"cores": 16, "memory_gib": 30}
            }),
            json!({
                "machine": "pc-b",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": 2,
                "capabilities": {"cores": 16, "memory_gib": 30}
            }),
        ],
    );
    let requested = request(&fixture, PlatformConstraint::Any);

    // pc-b has more headroom above its 7.5 GiB floor than pc-a.
    let probe = MapProbe::from_entries([
        (
            "pc-a",
            awake(RemoteLoad {
                mem_available_bytes: Some(12 * common::GIB),
                load_per_core: Some(0.1),
                ..Default::default()
            }),
        ),
        (
            "pc-b",
            awake(RemoteLoad {
                mem_available_bytes: Some(22 * common::GIB),
                load_per_core: Some(0.9),
                ..Default::default()
            }),
        ),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "pc-b"
    ));
    assert_eq!(preview.why(), "pc-b: 2 of 2 free, 22 GiB available");

    // Equal headroom: lower load_per_core wins.
    let tie_probe = MapProbe::from_entries([
        (
            "pc-a",
            awake(RemoteLoad {
                mem_available_bytes: Some(20 * common::GIB),
                load_per_core: Some(1.2),
                ..Default::default()
            }),
        ),
        (
            "pc-b",
            awake(RemoteLoad {
                mem_available_bytes: Some(20 * common::GIB),
                load_per_core: Some(0.3),
                ..Default::default()
            }),
        ),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &tie_probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "pc-b"
    ));
}

#[test]
fn awake_remote_beats_asleep_remote_and_lone_asleep_remote_passes() {
    use barge::run::{RemoteLiveState, RemoteLoad};

    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[
            json!({
                "machine": "sleeper",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": 2,
                "capabilities": {"cores": 32, "memory_gib": 64}
            }),
            json!({
                "machine": "awake-pc",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": 2,
                "capabilities": {"cores": 8, "memory_gib": 16}
            }),
        ],
    );
    let requested = request(&fixture, PlatformConstraint::Any);

    let probe = MapProbe::from_entries([
        ("sleeper", RemoteLiveState::Asleep),
        (
            "awake-pc",
            awake(RemoteLoad {
                mem_available_bytes: Some(10 * common::GIB),
                ..Default::default()
            }),
        ),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "awake-pc"
    ));

    // A lone sleeping remote passes filters and gets selected (to be woken).
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "sleeper",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 32, "memory_gib": 64}
        })],
    );
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "sleeper"
    ));
    assert_eq!(preview.why(), "sleeper: 2 of 2 free, asleep");
}

#[test]
fn daemon_without_load_block_places_by_slots_alone() {
    use barge::run::RemoteLiveState;

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("old-a", 1), remote("old-b", 1)]);
    let requested = request(&fixture, PlatformConstraint::Any);

    let probe = MapProbe::from_entries([
        (
            "old-a",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
        (
            "old-b",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(matches!(
        preview,
        RunPreview::Remote { ref machine, .. } if machine == "old-a"
    ));
    assert_eq!(preview.why(), "old-a: 1 of 1 free");
}

#[test]
fn remote_only_with_all_remotes_filtered_is_denied_naming_filter() {
    use barge::run::RemoteLoad;

    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "capabilities": {"cores": 16, "memory_gib": 30}
        })],
    );
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::RemoteOnly;

    let probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(20 * common::GIB),
            user_active: Some(true),
            user_active_source: barge::run::UserActivitySource::IdleMonitor,
            ..Default::default()
        }),
    )]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    match &preview {
        RunPreview::Denied {
            reason: DenyReason::MachinesFiltered { detail },
            why,
            ..
        } => {
            assert!(
                detail.contains("bazzite") && detail.contains("user active, source: idle_monitor")
            );
            assert!(why.contains("denied:") && why.contains("user active, source: idle_monitor"));
        }
        other => panic!("expected MachinesFiltered denial, got {other:?}"),
    }

    let res = fixture
        .barge
        .run_resolve_with_probe(&requested, None, &mut |_| {}, &probe)
        .unwrap();
    assert!(matches!(
        res,
        Resolution::Denied {
            reason: DenyReason::MachinesFiltered { .. },
            ..
        }
    ));
}

#[test]
fn host_critical_pressure_waits_for_remote_but_never_strands_a_matching_run() {
    use barge::os::{HostLoad, MemoryPressure};
    use barge::run::RemoteLoad;

    let fixture = Fixture::new();
    fixture.os.set_host_load(HostLoad {
        mem_available_bytes: Some(2 * common::GIB),
        pressure_level: Some(MemoryPressure::Critical),
        ..Default::default()
    });
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 1,
            "capabilities": {"cores": 16, "memory_gib": 30}
        })],
    );
    let requested = request(&fixture, PlatformConstraint::Any);
    let probe = MapProbe::from_entries([(
        "bazzite",
        awake(RemoteLoad {
            mem_available_bytes: Some(20 * common::GIB),
            user_active: Some(true),
            user_active_source: barge::run::UserActivitySource::IdleMonitor,
            ..Default::default()
        }),
    )]);

    // With a short wait, host critical pressure waits (doesn't short-circuit
    // immediately), then still places on host as the floor so the run is never
    // stranded.
    let wait = Duration::from_millis(40);
    let started = Instant::now();
    let res = fixture
        .barge
        .run_resolve_with_probe(&requested, Some(wait), &mut |_| {}, &probe)
        .unwrap();
    assert!(started.elapsed() >= wait);
    assert!(matches!(res, Resolution::LocalNative { .. }));
    assert!(
        res.why().contains("critical pressure, floor"),
        "unexpected why: {}",
        res.why()
    );
}

#[test]
fn run_targets_validates_min_available_gib_and_when_user_active() {
    let fixture = Fixture::new();
    let requested = request(&fixture, PlatformConstraint::Any);

    // Negative min_available_gib is rejected on load.
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "min_available_gib": -1.0
        })],
    );
    assert_eq!(
        fixture.barge.run_preview(&requested).unwrap_err().kind(),
        ErrorKind::UnknownState
    );

    // Invalid when_user_active value is rejected on load.
    declare_remotes(
        &fixture,
        &[json!({
            "machine": "bazzite",
            "platform": format!("{CONTAINER_OS}-amd64"),
            "max": 2,
            "when_user_active": "maybe"
        })],
    );
    assert_eq!(
        fixture.barge.run_preview(&requested).unwrap_err().kind(),
        ErrorKind::UnknownState
    );
}

#[test]
fn stalled_remote_probe_does_not_hold_account_lock() {
    use std::sync::{Arc, Barrier};

    use barge::run::{RemoteLiveState, RemoteLoad, RemoteStateProbe};

    struct BlockingProbe {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl RemoteStateProbe for BlockingProbe {
        fn probe(&self, _machine: &str) -> RemoteLiveState {
            self.entered.wait();
            self.release.wait();
            RemoteLiveState::Awake {
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
                load: Some(RemoteLoad {
                    mem_available_bytes: Some(20 * common::GIB),
                    ..Default::default()
                }),
            }
        }
    }

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("bazzite", 1)]);
    let requested = request(&fixture, PlatformConstraint::Any);

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let probe = BlockingProbe {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    };

    let barge_for_resolve = fixture.barge.clone();
    let req_for_resolve = requested.clone();
    let handle = std::thread::spawn(move || {
        barge_for_resolve
            .run_resolve_with_probe(&req_for_resolve, None, &mut |_| {}, &probe)
            .unwrap()
    });

    // Wait until the resolver is blocked inside `probe.probe(...)`.
    entered.wait();

    // Concurrent mutating account-lock operations must succeed immediately while
    // the remote probe is stalled.
    fixture
        .barge
        .machine_hold("other-pc", Some("maintenance".to_owned()))
        .unwrap();
    let status = fixture.barge.machine_status().unwrap();
    assert_eq!(status.holds.len(), 1);
    fixture.barge.machine_release("other-pc").unwrap();

    // Unblock the probe and confirm resolution finishes and publishes the lease.
    release.wait();
    let res = handle.join().unwrap();
    let lease = machine_lease(res);
    assert_eq!(lease.machine(), "bazzite");
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn older_daemons_and_display_targets_preserve_declaration_order() {
    use barge::run::{DisplayLock, LockState, RemoteLiveState, RemoteLoad};

    struct FixedLock(LockState);
    impl DisplayLock for FixedLock {
        fn lock_state(&self) -> LockState {
            self.0
        }
    }
    let fixture = Fixture::new();
    // First target has weaker static capabilities than the second.
    declare_remotes(
        &fixture,
        &[
            json!({
                "machine": "smaller-first",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": 2,
                "capabilities": {"cores": 4, "memory_gib": 8, "display": true}
            }),
            json!({
                "machine": "bigger-second",
                "platform": format!("{CONTAINER_OS}-amd64"),
                "max": 2,
                "capabilities": {"cores": 32, "memory_gib": 64, "display": true}
            }),
        ],
    );

    // 1. Two older daemons omitting `load` -> declaration order wins.
    let requested = request(&fixture, PlatformConstraint::Any);
    let old_probe = MapProbe::from_entries([
        (
            "smaller-first",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
        (
            "bigger-second",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &old_probe)
        .unwrap();
    assert!(
        matches!(preview, RunPreview::Remote { ref machine, .. } if machine == "smaller-first"),
        "expected declaration order for older daemons, got {preview:?}"
    );

    // 2. Display run across multiple display targets -> declaration order wins.
    let mut display_req = request(&fixture, PlatformConstraint::Any);
    display_req.needs.display = true;
    let preview = fixture
        .barge
        .run_preview_with_display(&display_req, &FixedLock(LockState::Locked))
        .unwrap();
    assert!(
        matches!(preview, RunPreview::Remote { ref machine, .. } if machine == "smaller-first"),
        "expected declaration order for display targets, got {preview:?}"
    );

    // 3. When live `load` is present and ties on headroom + load_per_core,
    //    higher static capabilities break the tie.
    // smaller-first floor: 8/2/2 = 2 GiB -> avail 12 GiB => 10 GiB headroom.
    // bigger-second floor: 64/2/2 = 16 GiB -> avail 26 GiB => 10 GiB headroom.
    let live_tie_probe = MapProbe::from_entries([
        (
            "smaller-first",
            awake(RemoteLoad {
                mem_available_bytes: Some(12 * common::GIB),
                load_per_core: Some(0.5),
                ..Default::default()
            }),
        ),
        (
            "bigger-second",
            awake(RemoteLoad {
                mem_available_bytes: Some(26 * common::GIB),
                load_per_core: Some(0.5),
                ..Default::default()
            }),
        ),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &live_tie_probe)
        .unwrap();
    assert!(
        matches!(preview, RunPreview::Remote { ref machine, .. } if machine == "bigger-second"),
        "expected static capabilities tie-break with live load, got {preview:?}"
    );
}

#[test]
fn host_critical_pressure_with_no_matching_remote_waits_for_clear_or_floor() {
    use barge::os::{HostLoad, MemoryPressure};

    let fixture = Fixture::new();
    // No remote targets declared at all.
    let requested = request(&fixture, PlatformConstraint::Any);

    // 1. Critical pressure persists past the wait budget -> waits, then applies host floor.
    fixture.os.set_host_load(HostLoad {
        mem_available_bytes: Some(2 * common::GIB),
        pressure_level: Some(MemoryPressure::Critical),
        ..Default::default()
    });
    let wait = Duration::from_millis(40);
    let started = Instant::now();
    let res = fixture
        .barge
        .run_resolve(&requested, Some(wait), &mut |_| {})
        .unwrap();
    assert!(started.elapsed() >= wait);
    assert!(matches!(res, Resolution::LocalNative { .. }));
    assert!(
        res.why().contains("critical pressure, floor"),
        "unexpected why: {}",
        res.why()
    );

    // 2. Pressure clears while waiting -> returns promptly without waiting the full budget.
    let os = fixture.os.clone();
    let clearer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(25));
        os.set_host_load(HostLoad {
            mem_available_bytes: Some(12 * common::GIB),
            pressure_level: Some(MemoryPressure::Normal),
            ..Default::default()
        });
    });
    let started = Instant::now();
    let res = fixture
        .barge
        .run_resolve(&requested, Some(Duration::from_secs(4)), &mut |_| {})
        .unwrap();
    clearer.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(matches!(res, Resolution::LocalNative { .. }));
    assert!(
        res.why().contains("host 12 GiB available") && !res.why().contains("critical"),
        "unexpected why: {}",
        res.why()
    );
}

#[test]
fn hold_released_during_another_probe_is_probed_before_leasing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use barge::run::{RemoteLiveState, RemoteLoad, RemoteStateProbe};

    struct SynchronizedProbe {
        other_entered: Arc<Barrier>,
        other_release: Arc<Barrier>,
        bazzite_probes: Arc<AtomicUsize>,
    }

    impl RemoteStateProbe for SynchronizedProbe {
        fn probe(&self, machine: &str) -> RemoteLiveState {
            if machine == "other" {
                self.other_entered.wait();
                self.other_release.wait();
                return RemoteLiveState::Awake {
                    labels: Vec::new(),
                    run_capabilities: Vec::new(),
                    run_images: Vec::new(),
                    native_refusal: None,
                    load: Some(RemoteLoad {
                        mem_available_bytes: Some(20 * common::GIB),
                        user_active: Some(true),
                        user_active_source: barge::run::UserActivitySource::IdleMonitor,
                        ..Default::default()
                    }),
                };
            }
            if machine == "bazzite" {
                self.bazzite_probes.fetch_add(1, Ordering::SeqCst);
                return RemoteLiveState::Awake {
                    labels: Vec::new(),
                    run_capabilities: Vec::new(),
                    run_images: Vec::new(),
                    native_refusal: None,
                    load: Some(RemoteLoad {
                        mem_available_bytes: Some(20 * common::GIB),
                        user_active: Some(true),
                        user_active_source: barge::run::UserActivitySource::IdleMonitor,
                        ..Default::default()
                    }),
                };
            }
            RemoteLiveState::Unknown
        }
    }

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("bazzite", 1), remote("other", 1)]);
    // Hold bazzite initially so the first unlocked sample skips it.
    fixture
        .barge
        .machine_hold("bazzite", Some("gaming".to_owned()))
        .unwrap();
    let requested = request(&fixture, PlatformConstraint::Any);

    let other_entered = Arc::new(Barrier::new(2));
    let other_release = Arc::new(Barrier::new(2));
    let bazzite_probes = Arc::new(AtomicUsize::new(0));
    let probe = SynchronizedProbe {
        other_entered: Arc::clone(&other_entered),
        other_release: Arc::clone(&other_release),
        bazzite_probes: Arc::clone(&bazzite_probes),
    };

    let barge_for_resolve = fixture.barge.clone();
    let req_for_resolve = requested.clone();
    let handle = std::thread::spawn(move || {
        barge_for_resolve
            .run_resolve_with_probe(&req_for_resolve, None, &mut |_| {}, &probe)
            .unwrap()
    });

    // While `other` is being probed, release bazzite's hold so bazzite becomes
    // eligible before `try_machine_lease` acquires the account lock.
    other_entered.wait();
    fixture.barge.machine_release("bazzite").unwrap();
    other_release.wait();

    let res = handle.join().unwrap();
    // bazzite must have been probed outside the lock and filtered (user active),
    // never leased unprobed.
    assert_eq!(bazzite_probes.load(Ordering::SeqCst), 1);
    assert!(
        matches!(res, Resolution::LocalNative { .. }),
        "expected host fallback after probing newly released bazzite, got {res:?}"
    );
    assert!(
        res.why()
            .contains("bazzite skipped (user active, source: idle_monitor)"),
        "unexpected why: {}",
        res.why()
    );
    assert!(fixture.barge.machine_status().unwrap().leases.is_empty());
}

#[test]
fn old_daemon_awake_does_not_beat_asleep_warm_slot() {
    use barge::run::RemoteLiveState;

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("old-awake", 1), remote("sleeper", 1)]);

    // Warm up `sleeper` for this repo by holding `old-awake` first.
    fixture.barge.machine_hold("old-awake", None).unwrap();
    let requested = request(&fixture, PlatformConstraint::Any);
    let lease = machine_lease(resolve(&fixture, &requested));
    assert_eq!(lease.machine(), "sleeper");
    fixture.barge.machine_return(lease.id()).unwrap();
    fixture.barge.machine_release("old-awake").unwrap();

    // Neither daemon reports a `load` block: `old-awake` answers awake without
    // `load`, while `sleeper` is asleep with the warm same-repo slot.
    // Slot-only placement must preserve warm-slot preference (`sleeper`).
    let probe = MapProbe::from_entries([
        (
            "old-awake",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
        ("sleeper", RemoteLiveState::Asleep),
    ]);
    let preview = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap();
    assert!(
        matches!(preview, RunPreview::Remote { ref machine, .. } if machine == "sleeper"),
        "expected warm sleeper to beat cold old-awake without load block, got {preview:?}"
    );
}

#[test]
fn local_only_does_not_wait_on_host_critical_pressure() {
    use barge::os::{HostLoad, MemoryPressure};

    let fixture = Fixture::new();
    fixture.os.set_host_load(HostLoad {
        mem_available_bytes: Some(2 * common::GIB),
        pressure_level: Some(MemoryPressure::Critical),
        ..Default::default()
    });
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.fallback = Fallback::LocalOnly;

    let started = Instant::now();
    let res = fixture
        .barge
        .run_resolve(&requested, Some(Duration::from_secs(2)), &mut |_| {})
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "local_only should resolve immediately, waited {:?}",
        started.elapsed()
    );
    assert!(matches!(res, Resolution::LocalNative { .. }));
}

#[test]
fn platform_needs_in_the_string_reach_the_display_placement() {
    use barge::run::{DisplayLock, LockState, PlatformRequirement};

    struct Unlocked;
    impl DisplayLock for Unlocked {
        fn lock_state(&self) -> LockState {
            LockState::Unlocked
        }
    }

    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        r#"{"host":{"display":true}}"#,
    )
    .unwrap();

    // `any+display` carries the display need in the string, with no request JSON.
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.set_platform(PlatformRequirement::parse("any+display").unwrap());
    assert!(requested.needs.display);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_display(&requested, &Unlocked)
            .unwrap(),
        RunPreview::LocalDisplay { .. }
    ));

    // `local+display` is the host display only, as `local` already is.
    let mut local = request(&fixture, PlatformConstraint::Any);
    local.set_platform(PlatformRequirement::parse("local+display").unwrap());
    assert_eq!(local.platform, PlatformConstraint::Local);
    assert!(matches!(
        fixture
            .barge
            .run_preview_with_display(&local, &Unlocked)
            .unwrap(),
        RunPreview::LocalDisplay { .. }
    ));
}

#[test]
fn run_targets_view_distinguishes_an_absent_file_from_an_empty_file() {
    let fixture = Fixture::new();
    assert!(fixture.barge.run_targets().unwrap().is_none());

    fs::write(fixture.barge.state_dir().join("run-targets.json"), "{}").unwrap();
    let targets = fixture
        .barge
        .run_targets()
        .unwrap()
        .expect("a present empty file has a view");
    assert!(targets.remote_targets().is_empty());
    assert!(targets.skipped_remote_targets().is_empty());
    assert!(targets.local_container_targets().is_empty());
    assert!(!targets.host_display());
}

#[test]
fn run_targets_view_lists_usable_and_skipped_declarations() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({
            "host": {"display": true},
            "remote": [
                {"machine": "future", "platform": "linux-x86_64", "max": 1, "future_field": true},
                {"machine": "build-pc", "platform": "linux-x86_64", "max": 2,
                 "display_only": true, "git_relay": true,
                 "capabilities": {"cores": 16, "memory_gib": 30, "gpu": true,
                                  "vram_gib": 8, "display": true}}
            ],
            "local_container": [
                {"profile": "future-container", "platforms": ["linux-any"], "future_policy": true},
                {"profile": "apple-container", "platforms": ["linux-any", "darwin-arm64"]}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let targets = fixture.barge.run_targets().unwrap().unwrap();
    assert!(targets.host_display());
    assert_eq!(targets.remote_targets().len(), 1);
    let remote = &targets.remote_targets()[0];
    assert_eq!(remote.machine(), "build-pc");
    assert_eq!(remote.platform(), "linux-x86_64");
    assert_eq!(remote.max(), 2);
    assert!(remote.display_only());
    assert_eq!(remote.git_relay_enabled(), Some(true));
    assert_eq!(remote.capabilities().cores(), 16);
    assert_eq!(remote.capabilities().memory_gib(), 30);
    assert!(remote.capabilities().gpu());
    assert_eq!(remote.capabilities().vram_gib(), 8);
    assert!(remote.capabilities().display());

    let skipped = &targets.skipped_remote_targets()[0];
    assert_eq!(skipped.machine(), "future");
    assert_eq!(
        skipped.note(),
        "run-targets field \"future_field\" needs a newer Barge"
    );
    let local = &targets.local_container_targets()[0];
    assert_eq!(targets.local_container_targets().len(), 1);
    assert_eq!(local.name(), "apple-container");
    assert_eq!(local.platforms(), ["linux-any", "darwin-arm64"]);
}

#[test]
fn run_targets_view_rejects_malformed_known_fields() {
    let fixture = Fixture::new();
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        r#"{"remote":[{"machine":"build-pc","platform":"linux-x86_64","max":"two"}]}"#,
    )
    .unwrap();

    let error = fixture.barge.run_targets().unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownState);
    assert!(error.message().contains("run-targets.json"));
}

#[test]
fn cwd_placement_skips_old_daemon_and_status_shows_cwd() {
    use barge::run::{CandidateStatus, RemoteLiveState};

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("old-pc", 1), remote("new-pc", 1)]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.cwd = Some("crates/app".to_owned());

    let probe_old_only = MapProbe::from_entries([(
        "old-pc",
        RemoteLiveState::Awake {
            load: None,
            labels: Vec::new(),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        },
    )]);
    // Declare only `old-pc` first so fallback to host shows the skip note.
    declare_remotes(&fixture, &[remote("old-pc", 1)]);
    let host_fallback = fixture
        .barge
        .run_preview_with_probe(&requested, &probe_old_only)
        .unwrap();
    assert!(matches!(host_fallback, RunPreview::LocalNative { .. }));
    assert!(
        host_fallback
            .why()
            .contains("old-pc skipped (cwd needs a newer barged)"),
        "unexpected why: {}",
        host_fallback.why()
    );
    assert!(host_fallback.candidates().iter().any(|c| {
        c.target == "old-pc"
            && c.status == CandidateStatus::Skipped
            && c.note == "cwd needs a newer barged"
    }));

    // With RemoteOnly, skipping an old daemon denies with MachinesFiltered.
    let mut remote_only = requested.clone();
    remote_only.fallback = Fallback::RemoteOnly;
    let denied = fixture
        .barge
        .run_preview_with_probe(&remote_only, &probe_old_only)
        .unwrap();
    assert!(
        matches!(
            denied,
            RunPreview::Denied {
                reason: DenyReason::MachinesFiltered { ref detail },
                ..
            } if detail.contains("old-pc: cwd needs a newer barged")
        ),
        "unexpected denial: {denied:?}"
    );

    // When both old and new daemons are present, the capable daemon wins and
    // machine_status shows `cwd` on the lease.
    declare_remotes(&fixture, &[remote("old-pc", 1), remote("new-pc", 1)]);
    let probe_both = MapProbe::from_entries([
        (
            "old-pc",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
        (
            "new-pc",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: vec!["cwd".to_owned()],
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);
    let Resolution::Remote {
        lease, candidates, ..
    } = fixture
        .barge
        .run_resolve_with_probe(&requested, None, &mut |_| {}, &probe_both)
        .unwrap()
    else {
        panic!("expected new-pc to be selected");
    };
    assert_eq!(lease.machine(), "new-pc");
    assert!(candidates.iter().any(|c| {
        c.target == "old-pc"
            && c.status == CandidateStatus::Skipped
            && c.note == "cwd needs a newer barged"
    }));

    let status = fixture.barge.machine_status().unwrap();
    assert_eq!(status.leases.len(), 1);
    assert_eq!(status.leases[0].cwd.as_deref(), Some("crates/app"));
    fixture.barge.machine_return(lease.id()).unwrap();
}

#[test]
fn cwd_normalises_dot_and_empty_and_rejects_invalid_before_placement() {
    use barge::run::RemoteLiveState;

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("old-pc", 1)]);
    let probe = MapProbe::from_entries([(
        "old-pc",
        RemoteLiveState::Awake {
            load: None,
            labels: Vec::new(),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        },
    )]);

    for raw in ["", "."] {
        let json = serde_json::json!({
            "platform": "any",
            "source": {"repo": "https://example.test/project.git", "base": "base", "tree": "tree"},
            "command": ["check"],
            "cwd": raw,
            "budget": {"secs": 30, "nanos": 0},
            "fallback": "remote_only",
            "owner": {"checkout": fixture.home}
        });
        let parsed: RunRequest = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.cwd, None, "raw {raw:?} should normalise to None");
        let preview = fixture
            .barge
            .run_preview_with_probe(&parsed, &probe)
            .unwrap();
        assert!(
            matches!(preview, RunPreview::Remote { ref machine, .. } if machine == "old-pc"),
            "normalised None cwd should not require cwd capability: {preview:?}"
        );
    }

    for invalid in ["/abs", "../escape", "a//b", ".git", ".git/hooks"] {
        let mut bad = request(&fixture, PlatformConstraint::Local);
        bad.cwd = Some(invalid.to_owned());
        let err = fixture.barge.run_preview(&bad).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Usage, "invalid {invalid:?}");
    }
}

#[test]
fn local_native_honours_cwd_and_refuses_missing_or_escaped_dir() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let checkout = fixture.temp.folder("checkout").unwrap();
    let outside = fixture.temp.folder("outside").unwrap();
    let sub = checkout.join("crates/sub");
    fs::create_dir_all(&sub).unwrap();
    symlink(&outside, checkout.join("escape")).unwrap();

    let prep_pwd = fixture.temp.child("prep.pwd");
    let cmd_pwd = fixture.temp.child("cmd.pwd");

    let mut req = request(&fixture, PlatformConstraint::Local);
    req.owner = RunOwner::Checkout(checkout.clone());
    req.version = barge::run::RunVersion::V2;
    req.cwd = Some("crates/sub".to_owned());
    req.prepare = Some(vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("pwd -P > {}", prep_pwd.display()),
    ]);
    req.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("pwd -P > {}", cmd_pwd.display()),
    ];

    let resolved = resolve(&fixture, &req);
    assert!(matches!(resolved, Resolution::LocalNative { .. }));

    let result = fixture.barge.run_local(&req).unwrap();
    assert_eq!(result.machine, "local");
    assert_eq!(result.cwd.as_deref(), Some("crates/sub"));
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
    let canonical_sub = fs::canonicalize(&sub).unwrap();
    assert_eq!(
        fs::read_to_string(&prep_pwd).unwrap().trim(),
        canonical_sub.to_string_lossy()
    );
    assert_eq!(
        fs::read_to_string(&cmd_pwd).unwrap().trim(),
        canonical_sub.to_string_lossy()
    );

    req.cwd = Some("missing".to_owned());
    let err = fixture.barge.run_local(&req).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert!(err.message().contains("cwd"), "{err}");

    req.cwd = Some("escape".to_owned());
    let err = fixture.barge.run_local(&req).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert!(err.message().contains("outside checkout"), "{err}");
}

#[test]
fn local_native_enforces_budget_and_kills_expired_child() {
    use barge::run::RunStage;

    let fixture = Fixture::new();
    let checkout = fixture.temp.folder("checkout").unwrap();

    // Command exceeding budget is killed and reported as BudgetExpired.
    let mut cmd_req = request(&fixture, PlatformConstraint::Local);
    cmd_req.owner = RunOwner::Checkout(checkout.clone());
    cmd_req.budget = Duration::from_millis(120);
    cmd_req.command = vec!["/bin/sleep".to_owned(), "10".to_owned()];

    let started = Instant::now();
    let result = fixture.barge.run_local(&cmd_req).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(result.outcome, RunOutcome::BudgetExpired);
    assert_eq!(result.failed_stage, None);
    assert!(
        elapsed < Duration::from_secs(3),
        "run_local waited past budget expiry: {elapsed:?}"
    );

    // Prepare exceeding budget ends at Preparing without running command.
    let marker = fixture.temp.child("command-ran");
    let mut prep_req = request(&fixture, PlatformConstraint::Local);
    prep_req.owner = RunOwner::Checkout(checkout);
    prep_req.version = barge::run::RunVersion::V2;
    prep_req.budget = Duration::from_millis(120);
    prep_req.prepare = Some(vec!["/bin/sleep".to_owned(), "10".to_owned()]);
    prep_req.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("touch {}", marker.display()),
    ];

    let started = Instant::now();
    let prep_result = fixture.barge.run_local(&prep_req).unwrap();
    let prep_elapsed = started.elapsed();
    assert_eq!(prep_result.outcome, RunOutcome::BudgetExpired);
    assert_eq!(prep_result.failed_stage, Some(RunStage::Preparing));
    assert!(!marker.exists(), "command ran after prepare budget expired");
    assert!(
        prep_elapsed < Duration::from_secs(3),
        "prepare waited past budget expiry: {prep_elapsed:?}"
    );
}

#[test]
fn local_native_refuses_unsupported_fields_and_zero_budget() {
    use barge::run::OutputSpec;

    let fixture = Fixture::new();
    let checkout = fixture.temp.folder("checkout").unwrap();
    let mut base = request(&fixture, PlatformConstraint::Local);
    base.owner = RunOwner::Checkout(checkout);
    base.command = vec!["true".to_owned()];

    let mut zero_budget = base.clone();
    zero_budget.budget = Duration::ZERO;
    let err = fixture.barge.run_local(&zero_budget).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage, "{err}");

    let mut with_outputs = base.clone();
    with_outputs.outputs = vec![OutputSpec {
        path: "out.txt".to_owned(),
        max_bytes: 64,
    }];
    with_outputs.outputs_max_bytes = Some(64);
    let err = fixture.barge.run_local(&with_outputs).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage, "{err}");

    let mut with_outputs_cap = base.clone();
    with_outputs_cap.outputs_max_bytes = Some(64);
    let err = fixture.barge.run_local(&with_outputs_cap).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage, "{err}");

    let mut with_secrets = base.clone();
    with_secrets.secrets = vec!["NPM_TOKEN".to_owned()];
    let err = fixture.barge.run_local(&with_secrets).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage, "{err}");

    let mut with_project = base.clone();
    with_project.container_project = Some("proj".to_owned());
    let err = fixture.barge.run_local(&with_project).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage, "{err}");

    let mut worktree_owner = base;
    worktree_owner.owner = RunOwner::Worktree("deadbeef".to_owned());
    let err = fixture.barge.run_local(&worktree_owner).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage, "{err}");
    assert!(
        err.message().contains("worktree pools have been removed"),
        "{err}"
    );
}

#[test]
fn local_native_budget_expiry_kills_descendants() {
    use std::process::Command;
    use std::sync::{Arc, OnceLock};

    use barge::{Barge, Clock};

    #[derive(Debug)]
    struct DescendantClock {
        origin: Instant,
        budget: Duration,
        pid_file: PathBuf,
        expired_at: OnceLock<Instant>,
    }

    impl Clock for DescendantClock {
        fn now_unix_ms(&self) -> u64 {
            0
        }

        fn now_monotonic(&self) -> Instant {
            // The workload publishes the PID by rename. Keep its startup and
            // fixture I/O outside the timed window.
            if self.pid_file.is_file() {
                self.expired_at.get_or_init(Instant::now);
                self.origin + self.budget
            } else {
                self.origin
            }
        }
    }

    let fixture = Fixture::new();
    let checkout = fixture.temp.folder("checkout").unwrap();
    let pid_file = fixture.temp.child("descendant.pid");
    let pid_tmp = fixture.temp.child("descendant.pid.tmp");

    let mut req = request(&fixture, PlatformConstraint::Local);
    req.owner = RunOwner::Checkout(checkout);
    req.budget = Duration::from_millis(350);
    req.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "/bin/sleep 30 & printf '%s' \"$!\" > \"$1\" && /bin/mv \"$1\" \"$2\" && wait".to_owned(),
        "_".to_owned(),
        pid_tmp.display().to_string(),
        pid_file.display().to_string(),
    ];

    let clock = Arc::new(DescendantClock {
        origin: Instant::now(),
        budget: req.budget,
        pid_file: pid_file.clone(),
        expired_at: OnceLock::new(),
    });
    let barge =
        Barge::open_with(fixture.barge.state_dir(), fixture.os.clone(), clock.clone()).unwrap();
    let result = barge.run_local(&req).unwrap();
    assert_eq!(result.outcome, RunOutcome::BudgetExpired);
    let elapsed = clock
        .expired_at
        .get()
        .expect("the descendant published its PID before expiry")
        .elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "run_local waited past budget expiry: {elapsed:?}"
    );

    let pid_text = fs::read_to_string(&pid_file).expect("descendant pid file must exist");
    let pid: u32 = pid_text.trim().parse().expect("numeric descendant pid");
    let pid_arg = pid.to_string();

    // Reparenting to init and reaping after SIGKILL can take a brief moment; poll briefly.
    let reap_deadline = Instant::now() + Duration::from_secs(1);
    let mut alive = true;
    while Instant::now() < reap_deadline {
        let status = Command::new("kill")
            .args(["-0", &pid_arg])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        if !status.success() {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if alive {
        let _ = Command::new("kill").args(["-KILL", &pid_arg]).status();
    }
    assert!(
        !alive,
        "background descendant {pid} survived local run budget expiry"
    );
}

#[test]
fn submodules_request_field_roundtrips_and_requires_v2() {
    use barge::run::{RunVersion, SubmoduleMode};

    let fixture = Fixture::new();
    let v2: RunRequest = serde_json::from_value(json!({
        "version": 2,
        "submodules": "checkout",
        "source": {"repo": "r", "base": "b", "tree": "t", "bundle": null, "patch": null},
        "command": ["check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": serde_json::to_value(RunOwner::Checkout(fixture.home.clone())).unwrap(),
    }))
    .unwrap();
    assert_eq!(v2.version, RunVersion::V2);
    assert_eq!(v2.submodules, Some(SubmoduleMode::Checkout));

    let v1: RunRequest = serde_json::from_value(json!({
        "version": 1,
        "submodules": "checkout",
        "source": {"repo": "r", "base": "b", "tree": "t", "bundle": null, "patch": null},
        "command": ["check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": serde_json::to_value(RunOwner::Checkout(fixture.home.clone())).unwrap(),
    }))
    .unwrap();
    assert_eq!(v1.submodules, Some(SubmoduleMode::Checkout));
    let preview_err = fixture.barge.run_preview(&v1).unwrap_err();
    assert!(
        preview_err.to_string().contains("require run version 2"),
        "{preview_err}"
    );
    assert!(resolve_err_not_ready(&fixture, &v1));

    let mut direct_v1 = request(&fixture, PlatformConstraint::Any);
    direct_v1.submodules = Some(SubmoduleMode::Checkout);
    assert!(fixture.barge.run_preview(&direct_v1).is_err());
    assert!(resolve_err_not_ready(&fixture, &direct_v1));
}

#[test]
fn env_place_defaults_roundtrip_and_default_to_empty() {
    let fixture = Fixture::new();
    let request: RunRequest = serde_json::from_value(json!({
        "version": 2,
        "env_place_defaults": {
            "CARGO_HOME": "$BARGE_SHARED_CACHE_DIR/cargo"
        },
        "source": {"repo": "r", "base": "b", "tree": "t"},
        "command": ["check"],
        "budget": {"secs": 30, "nanos": 0},
        "fallback": "remote_only",
        "owner": serde_json::to_value(RunOwner::Checkout(fixture.home.clone())).unwrap(),
    }))
    .unwrap();
    assert_eq!(
        request.env_place_defaults.get("CARGO_HOME"),
        Some(&"$BARGE_SHARED_CACHE_DIR/cargo".to_owned())
    );
    assert_eq!(
        serde_json::to_value(&request).unwrap()["env_place_defaults"]["CARGO_HOME"],
        "$BARGE_SHARED_CACHE_DIR/cargo"
    );

    let mut empty = request;
    empty.env_place_defaults.clear();
    assert_eq!(
        serde_json::to_value(empty)
            .unwrap()
            .get("env_place_defaults"),
        None
    );
}

#[test]
fn local_native_run_ignores_env_place_defaults() {
    use barge::run::RunVersion;

    let fixture = Fixture::new();
    let mut request = request(&fixture, PlatformConstraint::Local);
    request.version = RunVersion::V2;
    request.fallback = Fallback::LocalAllowed;
    request.env_place_defaults.insert(
        "BARGE_LOCAL_DEFAULT_PROBE".to_owned(),
        "must-not-be-injected".to_owned(),
    );
    request.command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "test -z \"${BARGE_LOCAL_DEFAULT_PROBE:-}\"".to_owned(),
    ];
    let result = fixture.barge.run_local(&request).unwrap();
    assert_eq!(result.outcome, RunOutcome::Exited { code: 0 });
}

fn resolve_err_not_ready(fixture: &Fixture, requested: &RunRequest) -> bool {
    fixture
        .barge
        .run_resolve(requested, None, &mut |_| {})
        .is_err()
}

#[test]
fn placement_skips_awake_machine_that_does_not_support_submodules() {
    use barge::run::{CandidateStatus, RemoteLiveState, RunVersion, SubmoduleMode};

    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("old-pc", 2), remote("new-pc", 1)]);
    let probe = MapProbe::from_entries([
        (
            "old-pc",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: Vec::new(),
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
        (
            "new-pc",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: vec!["submodules".to_owned()],
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);
    let mut requested = request(&fixture, PlatformConstraint::Any);
    requested.version = RunVersion::V2;
    requested.submodules = Some(SubmoduleMode::Checkout);

    let RunPreview::Remote {
        machine,
        candidates,
        ..
    } = fixture
        .barge
        .run_preview_with_probe(&requested, &probe)
        .unwrap()
    else {
        panic!("expected new-pc to be chosen when old-pc lacks submodules");
    };
    assert_eq!(machine, "new-pc");
    let skipped = candidates
        .iter()
        .find(|candidate| candidate.target == "old-pc")
        .unwrap();
    assert_eq!(skipped.status, CandidateStatus::Skipped);
    assert_eq!(skipped.note, "submodules need a newer barged");
}

#[test]
fn placement_skips_machine_known_to_refuse_native_runs_for_native_requests_only() {
    use barge::run::{CandidateStatus, RemoteLiveState};

    let fixture = Fixture::new();
    declare_remotes(
        &fixture,
        &[remote("broken-native", 1), remote("healthy-native", 1)],
    );
    let probe = MapProbe::from_entries([
        (
            "broken-native",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: vec!["images".to_owned()],
                run_images: vec!["playwright".to_owned()],
                native_refusal: Some("Landlock ABI 6 is below 9".to_owned()),
            },
        ),
        (
            "healthy-native",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: vec!["images".to_owned()],
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);

    // Native run skips broken-native and chooses healthy-native.
    let native_req = request(&fixture, PlatformConstraint::Any);
    let RunPreview::Remote {
        machine,
        candidates,
        ..
    } = fixture
        .barge
        .run_preview_with_probe(&native_req, &probe)
        .unwrap()
    else {
        panic!("expected healthy-native to be selected");
    };
    assert_eq!(machine, "healthy-native");
    let skipped = candidates
        .iter()
        .find(|candidate| candidate.target == "broken-native")
        .unwrap();
    assert_eq!(skipped.status, CandidateStatus::Skipped);
    assert!(
        skipped.note.contains("Landlock ABI 6 is below 9"),
        "{}",
        skipped.note
    );

    // Containerized run (request.image set) still selects broken-native because
    // it advertises the requested image and is not running natively.
    let mut image_req = request(&fixture, PlatformConstraint::Any);
    image_req.image = Some("playwright".to_owned());
    let RunPreview::Remote { machine, .. } = fixture
        .barge
        .run_preview_with_probe(&image_req, &probe)
        .unwrap()
    else {
        panic!("expected broken-native to be selected for containerized image run");
    };
    assert_eq!(machine, "broken-native");

    // Once broken-native recovers and reports native_refusal: None, placement
    // selects it again for native runs.
    let recovered_probe = MapProbe::from_entries([
        (
            "broken-native",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: vec!["images".to_owned()],
                run_images: vec!["playwright".to_owned()],
                native_refusal: None,
            },
        ),
        (
            "healthy-native",
            RemoteLiveState::Awake {
                load: None,
                labels: Vec::new(),
                run_capabilities: vec!["images".to_owned()],
                run_images: Vec::new(),
                native_refusal: None,
            },
        ),
    ]);
    let RunPreview::Remote { machine, .. } = fixture
        .barge
        .run_preview_with_probe(&native_req, &recovered_probe)
        .unwrap()
    else {
        panic!("expected recovered machine to be selected for native run");
    };
    assert_eq!(machine, "broken-native");
}
