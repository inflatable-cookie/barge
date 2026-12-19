#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! The caller's host capacity gates host placement: a host run holds a
//! reservation, a free remote slot still wins, and a run never strands when
//! its wait expires.

mod common;

use std::env::consts::{ARCH, OS};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use barge::os::{HostLoad, MemoryPressure};
use barge::run::{
    Capabilities, Fallback, HostCapacity, HostReservation, MachineLease, NoRemoteStateProbe,
    PlatformConstraint, RemoteLiveState, RemoteLoad, RemoteStateProbe, Resolution, RunOwner,
    RunRequest, RunSource, Waiting,
};
use barge::Barge;
use serde_json::{json, Value};

use common::Fixture;

const GIB: u64 = 1024 * 1024 * 1024;

/// A fake host capacity with a fixed number of permits. A reservation gives
/// its permit back when dropped.
#[derive(Clone)]
struct Permits(Arc<Mutex<u32>>);

impl Permits {
    fn new(count: u32) -> Self {
        Self(Arc::new(Mutex::new(count)))
    }

    fn free(&self) -> u32 {
        *self.0.lock().unwrap()
    }

    fn add(&self, count: u32) {
        *self.0.lock().unwrap() += count;
    }
}

impl HostCapacity for Permits {
    fn try_reserve(&self) -> Option<Box<dyn HostReservation>> {
        let mut free = self.0.lock().unwrap();
        if *free == 0 {
            return None;
        }
        *free -= 1;
        Some(Box::new(Permit(Arc::clone(&self.0))))
    }
}

struct Permit(Arc<Mutex<u32>>);

impl HostReservation for Permit {}

impl Drop for Permit {
    fn drop(&mut self) {
        *self.0.lock().unwrap() += 1;
    }
}

/// A remote whose memory is below its floor: 1 GiB free against a 16 GiB,
/// single-slot machine's default floor of 8 GiB.
struct Starved;

impl RemoteStateProbe for Starved {
    fn probe(&self, _machine: &str) -> RemoteLiveState {
        RemoteLiveState::Awake {
            labels: Vec::new(),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
            load: Some(RemoteLoad {
                mem_available_bytes: Some(GIB),
                mem_total_bytes: Some(16 * GIB),
                ..Default::default()
            }),
        }
    }
}

fn request(home: &Path, platform: PlatformConstraint, fallback: Fallback) -> RunRequest {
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
        fallback,
        container_project: None,
        owner: RunOwner::Checkout(home.to_owned()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        submodules: None,
    }
}

fn host_run(fixture: &Fixture) -> RunRequest {
    request(
        &fixture.home,
        PlatformConstraint::Any,
        Fallback::LocalAllowed,
    )
}

fn declare_remotes(fixture: &Fixture, remotes: &[Value]) {
    fs::write(
        fixture.barge.state_dir().join("run-targets.json"),
        json!({ "remote": remotes }).to_string(),
    )
    .unwrap();
}

fn remote(machine: &str, max: u32) -> Value {
    json!({"machine": machine, "platform": format!("{OS}-{ARCH}"), "max": max})
}

fn remote_with_memory(machine: &str, memory_gib: u32) -> Value {
    json!({
        "machine": machine,
        "platform": format!("{OS}-{ARCH}"),
        "max": 1,
        "capabilities": {"memory_gib": memory_gib},
    })
}

/// Take the one slot on the first remote, so a placement must wait for it.
fn occupy_remote(barge: &Barge, home: &Path) -> MachineLease {
    let requested = request(home, PlatformConstraint::Any, Fallback::RemoteOnly);
    match barge.run_resolve(&requested, None, &mut |_| {}).unwrap() {
        Resolution::Remote { lease, .. } => lease,
        other => panic!("expected the remote slot, got {other:?}"),
    }
}

fn is_host_with_reservation(resolution: &Resolution) -> bool {
    matches!(
        resolution,
        Resolution::LocalNative {
            reservation: Some(_),
            ..
        }
    )
}

#[test]
fn ten_runs_share_two_permits_and_each_admission_waits_for_a_release() {
    let fixture = Fixture::new();
    let permits = Permits::new(2);
    let (sent, received) = mpsc::channel();
    for _ in 0..10 {
        let barge = fixture.barge.clone();
        let requested = host_run(&fixture);
        let permits = permits.clone();
        let sent = sent.clone();
        thread::spawn(move || {
            let resolution = barge
                .run_resolve_with_capacity(
                    &requested,
                    None,
                    &mut |_| {},
                    &NoRemoteStateProbe,
                    Some(&permits),
                )
                .unwrap();
            sent.send(resolution).unwrap();
        });
    }

    let mut admitted = Vec::new();
    for _ in 0..2 {
        let resolution = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(is_host_with_reservation(&resolution), "{resolution:?}");
        admitted.push(resolution);
    }
    assert_eq!(permits.free(), 0);
    assert!(
        received.recv_timeout(Duration::from_millis(300)).is_err(),
        "no run is admitted beyond the two permits"
    );

    for _ in 2..10 {
        drop(admitted.remove(0));
        let resolution = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(is_host_with_reservation(&resolution), "{resolution:?}");
        admitted.push(resolution);
    }
    drop(admitted);
    assert_eq!(permits.free(), 2);
}

#[test]
fn a_free_remote_slot_beats_a_free_permit() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let permits = Permits::new(1);

    let resolution = fixture
        .barge
        .run_resolve_with_capacity(
            &host_run(&fixture),
            None,
            &mut |_| {},
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();

    let Resolution::Remote { lease, .. } = resolution else {
        panic!("expected the remote slot, got {resolution:?}");
    };
    assert_eq!(lease.machine(), "build-pc");
    assert_eq!(permits.free(), 1, "the remote run takes no permit");
}

#[test]
fn a_remote_slot_that_frees_while_waiting_wins_over_the_host() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let busy = occupy_remote(&fixture.barge, &fixture.home);
    let permits = Permits::new(0);
    let (sent, received) = mpsc::channel();
    let barge = fixture.barge.clone();
    let requested = host_run(&fixture);
    let waiting_permits = permits.clone();
    thread::spawn(move || {
        let resolution = barge
            .run_resolve_with_capacity(
                &requested,
                None,
                &mut |_| {},
                &NoRemoteStateProbe,
                Some(&waiting_permits),
            )
            .unwrap();
        sent.send(resolution).unwrap();
    });

    fixture.barge.machine_return(busy.id()).unwrap();
    drop(busy);
    let resolution = received.recv_timeout(Duration::from_secs(10)).unwrap();
    let Resolution::Remote { lease, .. } = resolution else {
        panic!("expected the freed remote, got {resolution:?}");
    };
    assert_eq!(lease.machine(), "build-pc");
    assert_eq!(permits.free(), 0);
}

#[test]
fn warn_pressure_does_not_block_the_host_but_critical_does() {
    let fixture = Fixture::new();
    fixture.os.set_host_load(HostLoad {
        pressure_level: Some(MemoryPressure::Warn),
        ..Default::default()
    });
    let permits = Permits::new(1);
    let resolution = fixture
        .barge
        .run_resolve_with_capacity(
            &host_run(&fixture),
            Some(Duration::ZERO),
            &mut |_| {},
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();
    assert!(is_host_with_reservation(&resolution), "{resolution:?}");
    assert_eq!(permits.free(), 0);
    drop(resolution);

    fixture.os.set_host_load(HostLoad {
        pressure_level: Some(MemoryPressure::Critical),
        ..Default::default()
    });
    let permits = Permits::new(1);
    let resolution = fixture
        .barge
        .run_resolve_with_capacity(
            &host_run(&fixture),
            Some(Duration::ZERO),
            &mut |_| {},
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();
    assert!(
        matches!(
            resolution,
            Resolution::LocalNative {
                reservation: None,
                ..
            }
        ),
        "a critical host never reserves: {resolution:?}"
    );
    assert_eq!(
        permits.free(),
        1,
        "no permit is taken under critical pressure"
    );
}

#[test]
fn every_remote_filtered_with_no_limit_lands_on_the_host_once_a_permit_frees() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote_with_memory("build-pc", 16)]);
    let permits = Permits::new(0);
    let (sent, received) = mpsc::channel();
    let barge = fixture.barge.clone();
    let requested = host_run(&fixture);
    let waiting_permits = permits.clone();
    thread::spawn(move || {
        let resolution = barge
            .run_resolve_with_capacity(
                &requested,
                None,
                &mut |_| {},
                &Starved,
                Some(&waiting_permits),
            )
            .unwrap();
        sent.send(resolution).unwrap();
    });

    permits.add(1);
    let resolution = received.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(is_host_with_reservation(&resolution), "{resolution:?}");
    let skipped = resolution.candidates().iter().any(|candidate| {
        candidate.target == "build-pc" && candidate.status == barge::run::CandidateStatus::Skipped
    });
    assert!(
        skipped,
        "the filtered remote is still named: {resolution:?}"
    );
}

#[test]
fn a_bounded_wait_names_what_it_awaits_then_the_host_takes_the_run_without_a_reservation() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let busy = occupy_remote(&fixture.barge, &fixture.home);
    let permits = Permits::new(0);
    let mut progress = Vec::new();

    let resolution = fixture
        .barge
        .run_resolve_with_capacity(
            &host_run(&fixture),
            Some(Duration::from_millis(60)),
            &mut |event| progress.push(event),
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();

    assert_eq!(
        progress.first(),
        Some(&Waiting {
            machine_or_profile: "build-pc".to_owned(),
            position: 1,
        })
    );
    assert!(
        matches!(
            resolution,
            Resolution::LocalNative {
                reservation: None,
                ..
            }
        ),
        "the expired wait leaves the host as the floor: {resolution:?}"
    );
    assert_eq!(permits.free(), 0);
    assert_eq!(fixture.barge.machine_status().unwrap().leases.len(), 1);
    drop(busy);
}

#[test]
fn a_host_only_wait_reports_the_host_as_awaited() {
    let fixture = Fixture::new();
    let permits = Permits::new(0);
    let mut progress = Vec::new();

    let resolution = fixture
        .barge
        .run_resolve_with_capacity(
            &host_run(&fixture),
            Some(Duration::from_millis(60)),
            &mut |event| progress.push(event),
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();

    assert_eq!(
        progress.first(),
        Some(&Waiting {
            machine_or_profile: "host".to_owned(),
            position: 1,
        })
    );
    assert!(matches!(resolution, Resolution::LocalNative { .. }));
}

#[test]
fn remote_only_and_local_only_never_touch_the_permits() {
    let fixture = Fixture::new();
    let permits = Permits::new(1);

    let remote_only = request(&fixture.home, PlatformConstraint::Any, Fallback::RemoteOnly);
    let denied = fixture
        .barge
        .run_resolve_with_capacity(
            &remote_only,
            None,
            &mut |_| {},
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();
    assert!(matches!(denied, Resolution::Denied { .. }), "{denied:?}");

    let mut local_only = host_run(&fixture);
    local_only.fallback = Fallback::LocalOnly;
    let placed = fixture
        .barge
        .run_resolve_with_capacity(
            &local_only,
            None,
            &mut |_| {},
            &NoRemoteStateProbe,
            Some(&permits),
        )
        .unwrap();
    assert!(
        matches!(
            placed,
            Resolution::LocalNative {
                reservation: None,
                ..
            }
        ),
        "{placed:?}"
    );
    assert_eq!(permits.free(), 1);
}

#[test]
fn without_capacity_the_host_is_taken_at_once_as_before() {
    let fixture = Fixture::new();
    declare_remotes(&fixture, &[remote("build-pc", 1)]);
    let busy = occupy_remote(&fixture.barge, &fixture.home);

    let resolution = fixture
        .barge
        .run_resolve_with_capacity(
            &host_run(&fixture),
            None,
            &mut |event| panic!("unexpected wait: {event:?}"),
            &NoRemoteStateProbe,
            None,
        )
        .unwrap();

    assert!(
        matches!(
            resolution,
            Resolution::LocalNative {
                reservation: None,
                ..
            }
        ),
        "{resolution:?}"
    );
    drop(busy);
}
