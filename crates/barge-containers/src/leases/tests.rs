use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use barge::container::{
    ContainerClass, ContainerEndReason, ContainerLease, ContainerLeaseOutcome,
    ContainerLeaseRequest, ContainerOwner,
};
use barge::{Barge, FakeOs, ManualClock};
use serde_json::json;

use super::*;

struct BargeFixture {
    _temp: tempfile::TempDir,
    state_dir: PathBuf,
    barge: Barge,
}

impl BargeFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().join("barge-state");
        let os = Arc::new(FakeOs::new());
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let barge = Barge::open_with(&state_dir, os, clock).expect("open injected barge instance");
        Self {
            _temp: temp,
            state_dir,
            barge,
        }
    }

    fn declare_profiles(&self, profiles: &[(&str, u32)]) {
        let entries: Vec<_> = profiles
            .iter()
            .map(|(name, max)| json!({ "name": name, "max": max }))
            .collect();
        fs::write(
            self.state_dir.join("container-profiles.json"),
            json!({ "profiles": entries }).to_string(),
        )
        .expect("write container-profiles.json");
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TeardownCall {
    profile: String,
    project: String,
    remove_volumes: bool,
}

struct FakeLeaseRuntime {
    running: Mutex<Vec<String>>,
    containers: Mutex<BTreeMap<String, Vec<ObservedContainer>>>,
    running_profiles_calls: AtomicUsize,
    list_containers_calls: Mutex<Vec<String>>,
    drop_on_list_containers: Mutex<Option<ContainerLease>>,
    drop_on_running_profiles_call: Mutex<Option<(usize, ContainerLease)>>,
    teardown_calls: Mutex<Vec<TeardownCall>>,
    teardown_results: Mutex<BTreeMap<(String, String), Result<TeardownOutcome, String>>>,
}

impl FakeLeaseRuntime {
    fn new(running: &[&str]) -> Self {
        Self {
            running: Mutex::new(running.iter().map(|s| (*s).to_owned()).collect()),
            containers: Mutex::new(BTreeMap::new()),
            running_profiles_calls: AtomicUsize::new(0),
            list_containers_calls: Mutex::new(Vec::new()),
            drop_on_list_containers: Mutex::new(None),
            drop_on_running_profiles_call: Mutex::new(None),
            teardown_calls: Mutex::new(Vec::new()),
            teardown_results: Mutex::new(BTreeMap::new()),
        }
    }

    fn drop_lease_on_list_containers(&self, lease: ContainerLease) {
        *self
            .drop_on_list_containers
            .lock()
            .expect("drop_on_list_containers lock") = Some(lease);
    }

    fn drop_lease_on_running_profiles_call(&self, call: usize, lease: ContainerLease) {
        *self
            .drop_on_running_profiles_call
            .lock()
            .expect("drop_on_running_profiles_call lock") = Some((call, lease));
    }

    fn set_containers(&self, profile: &str, rows: Vec<ObservedContainer>) {
        self.containers
            .lock()
            .expect("containers lock")
            .insert(profile.to_owned(), rows);
    }

    fn set_teardown_result(
        &self,
        profile: &str,
        project: &str,
        result: Result<TeardownOutcome, String>,
    ) {
        self.teardown_results
            .lock()
            .expect("teardown results lock")
            .insert((profile.to_owned(), project.to_owned()), result);
    }

    fn running_profiles_count(&self) -> usize {
        self.running_profiles_calls.load(Ordering::SeqCst)
    }

    fn list_containers_count(&self) -> usize {
        self.list_containers_calls
            .lock()
            .expect("list containers calls lock")
            .len()
    }

    fn teardown_calls(&self) -> Vec<TeardownCall> {
        self.teardown_calls
            .lock()
            .expect("teardown calls lock")
            .clone()
    }
}

impl LeaseRuntime for FakeLeaseRuntime {
    fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
        let call = self.running_profiles_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let dropped = {
            let mut drop_on_call = self
                .drop_on_running_profiles_call
                .lock()
                .expect("drop_on_running_profiles_call lock");
            if matches!(drop_on_call.as_ref(), Some((target, _)) if *target == call) {
                drop_on_call.take().map(|(_, lease)| lease)
            } else {
                None
            }
        };
        drop(dropped);
        Ok(self.running.lock().expect("running lock").clone())
    }

    fn list_containers(&self, profile: &str) -> Result<Vec<ObservedContainer>, LeaseError> {
        self.list_containers_calls
            .lock()
            .expect("list containers calls lock")
            .push(profile.to_owned());
        let dropped = self
            .drop_on_list_containers
            .lock()
            .expect("drop_on_list_containers lock")
            .take();
        drop(dropped);
        Ok(self
            .containers
            .lock()
            .expect("containers lock")
            .get(profile)
            .cloned()
            .unwrap_or_default())
    }

    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError> {
        self.teardown_calls
            .lock()
            .expect("teardown calls lock")
            .push(TeardownCall {
                profile: profile.to_owned(),
                project: project.to_owned(),
                remove_volumes,
            });
        let configured = self
            .teardown_results
            .lock()
            .expect("teardown results lock")
            .get(&(profile.to_owned(), project.to_owned()))
            .cloned();
        match configured {
            Some(Ok(outcome)) => Ok(outcome),
            Some(Err(message)) => Err(LeaseError::runtime(message)),
            None => Ok(TeardownOutcome::ok(0)),
        }
    }
}

fn worker_request(
    profile: &str,
    project: &str,
    checkout: &Path,
    hold: bool,
) -> ContainerLeaseRequest {
    let canonical = fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_path_buf());
    ContainerLeaseRequest {
        profile: profile.to_owned(),
        project: project.to_owned(),
        owner: ContainerOwner::Checkout(canonical),
        class: ContainerClass::Worker,
        hold,
        wait: None,
    }
}

#[test]
fn not_managed_passes_through_when_profiles_missing_or_profile_undeclared() {
    let fixture = BargeFixture::new();
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let checkout = fixture._temp.path().join("repo");
    fs::create_dir_all(&checkout).expect("mkdir checkout");
    let req = worker_request("dev", "demo-web", &checkout, false);
    let opts = LeaseAcquireOptions::new(Duration::from_secs(1), Duration::from_millis(25));

    let outcome = acquire_container_lease(Some(&fixture.barge), &runtime, &req, &opts)
        .expect("missing container-profiles.json passes through");
    assert!(matches!(outcome, LeaseAcquireOutcome::NotManaged));

    fixture.declare_profiles(&[("release", 1)]);
    let outcome = acquire_container_lease(Some(&fixture.barge), &runtime, &req, &opts)
        .expect("undeclared profile passes through");
    assert!(matches!(outcome, LeaseAcquireOutcome::NotManaged));

    let outcome =
        acquire_container_lease(None, &runtime, &req, &opts).expect("absent barge passes through");
    assert!(matches!(outcome, LeaseAcquireOutcome::NotManaged));
    assert_eq!(runtime.running_profiles_count(), 0);
}

#[test]
fn sweep_handles_owner_ended_and_hold_released_with_exact_volume_policy() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);

    let gone_checkout = fixture._temp.path().join("deleted-wt");
    fs::create_dir_all(&gone_checkout).expect("mkdir gone");
    let live_checkout = fixture._temp.path().join("live-wt");
    fs::create_dir_all(&live_checkout).expect("mkdir live");

    // 1. OwnerEnded -> remove_volumes: true
    let owner_ended_req = worker_request("dev", "proj-gone", &gone_checkout, false);
    let owner_lease = match fixture
        .barge
        .container_lease(&owner_ended_req)
        .expect("lease owner_ended")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease for proj-gone"),
    };
    let owner_lease_id = owner_lease.id().to_owned();
    drop(owner_lease);
    fs::remove_dir_all(&gone_checkout).expect("remove gone checkout");

    // 2. HoldReleased -> remove_volumes: false
    let hold_req = worker_request("dev", "proj-held", &live_checkout, true);
    let held_lease = match fixture
        .barge
        .container_lease(&hold_req)
        .expect("lease held")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease for proj-held"),
    };
    let held_lease_id = held_lease.id().to_owned();
    drop(held_lease);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_teardown_result("dev", "proj-gone", Ok(TeardownOutcome::ok(1)));
    runtime.set_teardown_result("dev", "proj-held", Ok(TeardownOutcome::ok(1)));

    let report = sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
        .expect("sweep ok");
    assert!(report.ok());
    assert_eq!(report.returned_leases.len(), 2);

    let calls = runtime.teardown_calls();
    assert_eq!(calls.len(), 2);
    let gone_call = calls
        .iter()
        .find(|call| call.project == "proj-gone")
        .expect("proj-gone teardown");
    assert_eq!(gone_call.profile, "dev");
    assert!(gone_call.remove_volumes);
    let held_call = calls
        .iter()
        .find(|call| call.project == "proj-held")
        .expect("proj-held teardown");
    assert_eq!(held_call.profile, "dev");
    assert!(!held_call.remove_volumes);

    assert!(fixture.barge.container_status().expect("status").is_empty());
    assert!(report
        .returned_leases
        .iter()
        .any(|entry| entry.id == owner_lease_id && entry.reason == ContainerEndReason::OwnerEnded));
    assert!(
        report
            .returned_leases
            .iter()
            .any(|entry| entry.id == held_lease_id
                && entry.reason == ContainerEndReason::HoldReleased)
    );
}

#[test]
fn unconfirmed_owner_ended_checkout_is_retained_during_sweep_and_acquire_wait() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);

    let missing_parent = fixture._temp.path().join("unmounted-volume");
    let owner_checkout = missing_parent.join("worktrees").join("owner-wt");
    fs::create_dir_all(&owner_checkout).expect("create owner checkout");

    let owner = match fixture
        .barge
        .container_lease(&worker_request(
            "dev",
            "proj-unmounted",
            &owner_checkout,
            false,
        ))
        .expect("owner lease")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected owner lease"),
    };
    let owner_id = owner.id().to_owned();
    drop(owner);

    fs::remove_dir_all(&missing_parent).expect("simulate unmounted volume");

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let report = sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
        .expect("sweep");
    assert!(runtime.teardown_calls().is_empty());
    assert!(report.returned_leases.is_empty());
    let remaining = fixture.barge.container_status().expect("status");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, owner_id);

    let wait_checkout = fixture._temp.path().join("waiter-wt");
    fs::create_dir_all(&wait_checkout).expect("create waiter checkout");
    let request = worker_request("dev", "proj-waiter", &wait_checkout, false);
    let wait_runtime = FakeLeaseRuntime::new(&["dev"]);
    let opts = LeaseAcquireOptions::new(Duration::from_millis(30), Duration::from_millis(5));
    let result = acquire_container_lease(Some(&fixture.barge), &wait_runtime, &request, &opts);
    assert!(matches!(result, Err(LeaseError::Full(_))));
    assert_eq!(wait_runtime.running_profiles_count(), 1);
    assert!(wait_runtime.teardown_calls().is_empty());
    let remaining = fixture.barge.container_status().expect("status");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, owner_id);
}

#[test]
fn sweep_retains_lease_when_teardown_fails() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);
    let checkout = fixture._temp.path().join("wt-fail");
    fs::create_dir_all(&checkout).expect("mkdir");

    let req = worker_request("dev", "proj-fail", &checkout, true);
    let lease = match fixture.barge.container_lease(&req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease"),
    };
    let lease_id = lease.id().to_owned();
    drop(lease);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let partial_failure = TeardownOutcome::with_failures(
        0,
        vec![TeardownFailure::new(
            "proj-fail-app-1",
            "container rm timed out",
        )],
    );
    runtime.set_teardown_result("dev", "proj-fail", Ok(partial_failure));

    let report = sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
        .expect("sweep");
    assert!(!report.ok());
    assert!(report.returned_leases.is_empty());
    assert_eq!(report.retained_failures.len(), 1);
    assert_eq!(report.retained_failures[0].lease_id, lease_id);
    assert_eq!(
        report.retained_failures[0].kind,
        SweepFailureKind::EndedLease
    );

    let remaining = fixture.barge.container_status().expect("status");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, lease_id);

    runtime.set_teardown_result("dev", "proj-fail", Ok(TeardownOutcome::ok(1)));
    let retry_report =
        sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
            .expect("retry");
    assert!(retry_report.ok());
    assert_eq!(retry_report.returned_leases.len(), 1);
    assert!(fixture.barge.container_status().expect("status").is_empty());
}

#[test]
fn stopped_profile_does_not_tear_down_or_return_leases() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4), ("stopped", 4)]);

    let checkout = fixture._temp.path().join("wt-stopped");
    fs::create_dir_all(&checkout).expect("mkdir");

    // Ended lease on stopped profile.
    let ended_req = worker_request("stopped", "proj-ended", &checkout, true);
    let ended_lease = match fixture.barge.container_lease(&ended_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease"),
    };
    let ended_id = ended_lease.id().to_owned();
    drop(ended_lease);

    // Live lease on stopped profile.
    let live_req = worker_request("stopped", "proj-live", &checkout, true);
    let _live_lease = match fixture.barge.container_lease(&live_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease"),
    };

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let report = sweep_profile_leases(
        Some(&fixture.barge),
        &runtime,
        "stopped",
        &SweepOptions::new(),
    )
    .expect("stopped profile sweep");
    assert!(!report.ok());
    assert_eq!(report.stopped_profiles, vec!["stopped".to_owned()]);
    assert!(report.profiles_swept.is_empty());
    assert!(report.returned_leases.is_empty());
    assert_eq!(report.retained_failures.len(), 1);
    assert_eq!(report.retained_failures[0].lease_id, ended_id);
    assert!(runtime.teardown_calls().is_empty());
    assert_eq!(fixture.barge.container_status().expect("status").len(), 2);

    // Global sweep also records stopped profile without touching its leases.
    let global = sweep_all_running_profiles(Some(&fixture.barge), &runtime, &SweepOptions::new())
        .expect("global sweep");
    assert_eq!(global.profiles_swept, vec!["dev".to_owned()]);
    assert_eq!(global.stopped_profiles, vec!["stopped".to_owned()]);
    assert_eq!(global.retained_failures.len(), 1);
    assert!(runtime.teardown_calls().is_empty());
    assert_eq!(fixture.barge.container_status().expect("status").len(), 2);
}

#[test]
fn sweep_tears_down_orphan_barge_lease_containers() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);

    let gone_checkout = fixture._temp.path().join("orphan-gone");
    let live_checkout = fixture._temp.path().join("orphan-live");
    fs::create_dir_all(&live_checkout).expect("mkdir live");

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_containers(
        "dev",
        vec![
            ObservedContainer::new("orphan-gone-app-1")
                .with_project("orphan-gone-proj")
                .with_barge_lease("dead-lease-1")
                .with_owner_path(&gone_checkout),
            ObservedContainer::new("orphan-live-app-1")
                .with_project("orphan-live-proj")
                .with_barge_lease("dead-lease-2")
                .with_owner_path(&live_checkout),
        ],
    );

    let report = sweep_all_running_profiles(Some(&fixture.barge), &runtime, &SweepOptions::new())
        .expect("global sweep");
    assert!(report.ok());
    assert_eq!(report.orphans_torn_down.len(), 2);

    let calls = runtime.teardown_calls();
    let gone_call = calls
        .iter()
        .find(|c| c.project == "orphan-gone-proj")
        .expect("gone orphan teardown");
    assert!(gone_call.remove_volumes);
    let live_call = calls
        .iter()
        .find(|c| c.project == "orphan-live-proj")
        .expect("live orphan teardown");
    assert!(!live_call.remove_volumes);
}

#[test]
fn sweep_skips_orphan_when_live_lease_holds_same_profile_and_project() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);
    let checkout = fixture._temp.path().join("shared-checkout");
    fs::create_dir_all(&checkout).expect("mkdir checkout");

    let live_req = worker_request("dev", "proj-shared", &checkout, true);
    let live_lease = match fixture
        .barge
        .container_lease(&live_req)
        .expect("lease live")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected live lease"),
    };
    let live_id = live_lease.id().to_owned();

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_containers(
        "dev",
        vec![
            ObservedContainer::new("proj-shared-stale-1")
                .with_project("proj-shared")
                .with_barge_lease("stale-returned-lease")
                .with_owner_path(&checkout),
            ObservedContainer::new("proj-shared-live-1")
                .with_project("proj-shared")
                .with_barge_lease(&live_id)
                .with_owner_path(&checkout),
        ],
    );

    let report = sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
        .expect("sweep");
    assert!(report.ok());
    assert!(runtime.teardown_calls().is_empty());
    assert!(report.orphans_torn_down.is_empty());
    assert_eq!(report.skipped_orphans.len(), 1);
    assert_eq!(report.skipped_orphans[0].lease_id, "stale-returned-lease");
    assert_eq!(report.skipped_orphans[0].held_by_lease_id, live_id);
    assert_eq!(report.skipped_orphans[0].project, "proj-shared");

    drop(live_lease);
}

#[test]
fn sweep_is_a_no_op_without_barge_and_does_not_tear_down_orphans() {
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_containers(
        "dev",
        vec![ObservedContainer::new("some-app-1")
            .with_project("some-proj")
            .with_barge_lease("foreign-lease-id")
            .with_owner_path("/tmp/nonexistent-owner")],
    );

    let profile_report =
        sweep_profile_leases(None, &runtime, "dev", &SweepOptions::new()).expect("profile sweep");
    assert!(!profile_report.barge_managed);
    assert!(profile_report.ok());
    assert!(profile_report.orphans_torn_down.is_empty());
    assert!(runtime.teardown_calls().is_empty());

    let global_report =
        sweep_all_running_profiles(None, &runtime, &SweepOptions::new()).expect("global sweep");
    assert!(!global_report.barge_managed);
    assert!(global_report.ok());
    assert!(global_report.orphans_torn_down.is_empty());
    assert!(runtime.teardown_calls().is_empty());
}

#[test]
fn open_host_barge_and_sweep_surface_unknown_state_and_io_errors() {
    assert!(
        classify_open_barge_result(Err(barge::Error::not_found("missing")))
            .expect("not_found is unmanaged")
            .is_none()
    );
    assert!(
        classify_open_barge_result(Err(barge::Error::unsupported("unsupported")))
            .expect("unsupported is unmanaged")
            .is_none()
    );
    assert!(classify_open_barge_result(Err(barge::Error::unknown_state("corrupt state"))).is_err());
    assert!(
        classify_open_barge_result(Err(barge::Error::io_message("permission denied"))).is_err()
    );

    let fixture = BargeFixture::new();
    let leases_dir = fixture.state_dir.join("container-leases");
    fs::create_dir_all(&leases_dir).expect("mkdir leases");
    fs::write(leases_dir.join("corrupt.json"), "{not valid json").expect("write corrupt");

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_containers(
        "dev",
        vec![ObservedContainer::new("orphan-app-1")
            .with_project("orphan-proj")
            .with_barge_lease("any-lease")
            .with_owner_path("/tmp/some-checkout")],
    );

    let err = sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
        .expect_err("corrupt barge state must error");
    assert!(!err.to_string().is_empty());
    assert!(
        runtime.teardown_calls().is_empty(),
        "unreadable barge state must never trigger orphan teardown"
    );
}

#[test]
fn missing_parent_or_unmounted_volume_keeps_volumes_on_orphan_teardown() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);

    let missing_parent_checkout = fixture
        ._temp
        .path()
        .join("missing-parent")
        .join("wt-1")
        .join("checkout");
    let unmounted_vol_checkout = Path::new("/Volumes/UnmountedDrive/worktrees/wt-1/checkout");
    let mount_root = Path::new("/Volumes/UnmountedDrive");

    assert!(!is_checkout_confirmed_gone(&missing_parent_checkout));
    assert!(!is_checkout_confirmed_gone(unmounted_vol_checkout));
    assert!(!is_checkout_confirmed_gone(mount_root));

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_containers(
        "dev",
        vec![ObservedContainer::new("unmounted-app-1")
            .with_project("unmounted-proj")
            .with_barge_lease("dead-lease-missing-parent")
            .with_owner_path(&missing_parent_checkout)],
    );

    let report = sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
        .expect("sweep");
    assert!(report.ok());
    assert_eq!(report.orphans_torn_down.len(), 1);
    let calls = runtime.teardown_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].project, "unmounted-proj");
    assert!(!calls[0].remove_volumes, "missing parent must keep volumes");
}

#[test]
fn acquire_timeout_refusal_surfaces_sweep_failures() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let checkout = fixture._temp.path().join("wt-sweep-fail");
    fs::create_dir_all(&checkout).expect("mkdir");

    let ended_req = worker_request("dev", "proj-stuck", &checkout, true);
    let ended_lease = match fixture.barge.container_lease(&ended_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease"),
    };
    drop(ended_lease);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_teardown_result(
        "dev",
        "proj-stuck",
        Err("container rm timed out".to_owned()),
    );

    let second_req = worker_request("dev", "proj-next", &checkout, false);
    let opts = LeaseAcquireOptions::new(Duration::from_millis(40), Duration::from_millis(20));
    let err = acquire_container_lease(Some(&fixture.barge), &runtime, &second_req, &opts)
        .expect_err("full pool times out");
    let LeaseError::Full(full) = &err else {
        panic!("expected LeaseError::Full, got {err:?}");
    };
    assert_eq!(full.profile, "dev");
    assert_eq!(full.active, 1);
    assert_eq!(full.max, 1);
    assert!(full
        .sweep_notes
        .iter()
        .any(|note| note.contains("dev/proj-stuck") && note.contains("container rm timed out")));
    let msg = err.to_string();
    assert!(msg.contains("dev/proj-stuck"), "{msg}");
    assert!(msg.contains("container rm timed out"), "{msg}");
}

#[test]
fn fast_path_free_slot_makes_zero_runtime_calls_when_no_ended_leases() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);
    let checkout = fixture._temp.path().join("wt-fast");
    fs::create_dir_all(&checkout).expect("mkdir");

    let active_req = worker_request("dev", "proj-active", &checkout, true);
    let _active_lease = match fixture.barge.container_lease(&active_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected active lease"),
    };

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let next_req = worker_request("dev", "proj-fast", &checkout, true);
    let opts = LeaseAcquireOptions::new(Duration::from_secs(1), Duration::from_millis(25));
    let outcome = acquire_container_lease(Some(&fixture.barge), &runtime, &next_req, &opts)
        .expect("acquire free slot");
    assert!(matches!(
        outcome,
        LeaseAcquireOutcome::Leased(ref lease) if lease.project() == "proj-fast"
    ));
    assert_eq!(runtime.running_profiles_count(), 0);
    assert_eq!(runtime.list_containers_count(), 0);
    assert!(runtime.teardown_calls().is_empty());
}

#[test]
fn repeated_full_wait_slices_run_at_most_one_orphan_scan_when_no_leases_ended() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let checkout = fixture._temp.path().join("wt-full-slices");
    fs::create_dir_all(&checkout).expect("mkdir");

    let held_req = worker_request("dev", "proj-held", &checkout, true);
    let _held_lease = match fixture.barge.container_lease(&held_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected held lease"),
    };

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let second_req = worker_request("dev", "proj-waiter", &checkout, false);
    let opts = LeaseAcquireOptions::new(Duration::from_millis(95), Duration::from_millis(20));
    let mut notices = Vec::new();
    let err = acquire_container_lease_with_notice(
        Some(&fixture.barge),
        &runtime,
        &second_req,
        &opts,
        &mut |notice| notices.push(notice.clone()),
    )
    .expect_err("full pool times out across multiple slices");
    assert!(err.to_string().contains("1/1"), "{err}");
    assert_eq!(notices.len(), 1, "wait notice emitted once");
    assert_eq!(runtime.running_profiles_count(), 1);
    assert_eq!(runtime.list_containers_count(), 1);
    assert!(runtime.teardown_calls().is_empty());

    let ended_only =
        sweep_ended_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new())
            .expect("ended-only sweep");
    assert!(ended_only.barge_managed);
    assert_eq!(runtime.running_profiles_count(), 1);
    assert_eq!(runtime.list_containers_count(), 1);
}

#[test]
fn newly_ended_lease_mid_wait_is_detected_torn_down_and_reclaimed_without_rescan() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let checkout = fixture._temp.path().join("wt-mid-wait");
    fs::create_dir_all(&checkout).expect("mkdir");

    let first_req = worker_request("dev", "proj-first", &checkout, true);
    let first_lease = match fixture.barge.container_lease(&first_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected first lease"),
    };

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_teardown_result("dev", "proj-first", Ok(TeardownOutcome::ok(1)));
    // Drop the held lease deterministically during the first Full slice's
    // orphan scan so the second (EndedOnly) slice observes and reclaims it.
    runtime.drop_lease_on_list_containers(first_lease);
    let second_req = worker_request("dev", "proj-second", &checkout, false);
    let opts = LeaseAcquireOptions::new(Duration::from_secs(2), Duration::from_millis(25));

    let acquired = acquire_container_lease(Some(&fixture.barge), &runtime, &second_req, &opts)
        .expect("wait loop reclaims newly ended lease");
    assert!(matches!(
        acquired,
        LeaseAcquireOutcome::Leased(ref lease) if lease.project() == "proj-second"
    ));

    assert_eq!(runtime.list_containers_count(), 1);
    assert_eq!(runtime.running_profiles_count(), 2);
    let teardowns = runtime.teardown_calls();
    assert_eq!(teardowns.len(), 1);
    assert_eq!(teardowns[0].profile, "dev");
    assert_eq!(teardowns[0].project, "proj-first");
    assert!(!teardowns[0].remove_volumes);
}

#[test]
fn contended_sweep_lock_causes_acquire_to_skip_sweeps_without_blocking_or_calling_runtime() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let checkout = fixture._temp.path().join("wt-contended");
    fs::create_dir_all(&checkout).expect("mkdir");

    let ended_req = worker_request("dev", "proj-ended", &checkout, true);
    let ended_lease = match fixture.barge.container_lease(&ended_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected ended lease"),
    };
    drop(ended_lease);

    let default_lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    assert_eq!(
        default_lock_dir,
        fixture.state_dir.join(DEFAULT_SWEEP_LOCKS_DIR)
    );
    let held_lock = acquire_profile_sweep_lock(&default_lock_dir, "dev", SweepLockMode::Blocking)
        .expect("acquire external sweep lock")
        .expect("lock held");
    assert_eq!(held_lock.path(), default_lock_dir.join("dev.lock"));

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let free_req = worker_request("dev", "proj-free", &checkout, true);
    let opts = LeaseAcquireOptions::new(Duration::from_millis(40), Duration::from_millis(15));
    let acquired = acquire_container_lease(Some(&fixture.barge), &runtime, &free_req, &opts)
        .expect("contended sweep lock does not block or error");
    assert!(matches!(
        acquired,
        LeaseAcquireOutcome::Leased(ref lease) if lease.project() == "proj-free"
    ));
    assert_eq!(runtime.running_profiles_count(), 0);
    assert_eq!(runtime.list_containers_count(), 0);
    assert!(runtime.teardown_calls().is_empty());

    let full_req = worker_request("dev", "proj-blocked", &checkout, false);
    let err = acquire_container_lease(Some(&fixture.barge), &runtime, &full_req, &opts)
        .expect_err("full pool times out cleanly while sweep lock is held");
    assert!(err.to_string().contains("2/2"), "{err}");
    assert_eq!(runtime.running_profiles_count(), 0);
    assert_eq!(runtime.list_containers_count(), 0);
    assert!(runtime.teardown_calls().is_empty());

    assert_eq!(
        fixture.barge.container_status().expect("status").len(),
        2,
        "Barge container_status must ignore container-sweep-locks"
    );
    drop(held_lock);
}

#[test]
fn blocking_sweep_waits_for_held_lock_and_rereads_status_before_full_sweep() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);
    let checkout = fixture._temp.path().join("wt-blocking-lock");
    fs::create_dir_all(&checkout).expect("mkdir");

    let already_handled_req = worker_request("dev", "proj-already-handled", &checkout, true);
    let already_handled_lease = match fixture
        .barge
        .container_lease(&already_handled_req)
        .expect("lease 1")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease 1"),
    };
    let already_handled_id = already_handled_lease.id().to_owned();
    drop(already_handled_lease);

    let still_ended_req = worker_request("dev", "proj-still-ended", &checkout, true);
    let still_ended_lease = match fixture
        .barge
        .container_lease(&still_ended_req)
        .expect("lease 2")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease 2"),
    };
    drop(still_ended_lease);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_teardown_result("dev", "proj-still-ended", Ok(TeardownOutcome::ok(1)));
    runtime.set_containers(
        "dev",
        vec![ObservedContainer::new("orphan-app-1")
            .with_project("orphan-proj")
            .with_barge_lease("orphan-lease-id")
            .with_owner_path(&checkout)],
    );
    runtime.set_teardown_result("dev", "orphan-proj", Ok(TeardownOutcome::ok(1)));

    // Use a caller-supplied custom lock directory override to verify override wiring too.
    let custom_lock_dir = fixture._temp.path().join("custom-locks");
    let sweep_opts = SweepOptions::new().with_lock_dir(&custom_lock_dir);
    let held_lock = acquire_profile_sweep_lock(&custom_lock_dir, "dev", SweepLockMode::Blocking)
        .expect("acquire external sweep lock")
        .expect("lock held");

    let (started_tx, started_rx) = mpsc::channel();
    let report = std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            started_tx.send(()).expect("signal thread start");
            sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &sweep_opts)
        });
        started_rx.recv().expect("wait for thread start");
        // Verify TryLock sees contention while we still hold the lock.
        assert!(
            acquire_profile_sweep_lock(&custom_lock_dir, "dev", SweepLockMode::TryLock)
                .expect("try lock")
                .is_none()
        );
        assert_eq!(runtime.running_profiles_count(), 0);
        assert!(runtime.teardown_calls().is_empty());

        // Simulate the first sweeper finishing lease 1 before releasing the lock.
        fixture
            .barge
            .container_return(&already_handled_id)
            .expect("return lease 1");
        drop(held_lock);

        handle.join().expect("sweep thread").expect("sweep report")
    });

    assert!(report.ok());
    assert_eq!(report.returned_leases.len(), 1);
    assert_eq!(report.returned_leases[0].project, "proj-still-ended");
    assert_eq!(report.orphans_torn_down.len(), 1);
    assert_eq!(report.orphans_torn_down[0].project, "orphan-proj");

    let teardowns = runtime.teardown_calls();
    assert_eq!(teardowns.len(), 2);
    assert!(
        !teardowns
            .iter()
            .any(|c| c.project == "proj-already-handled"),
        "blocking sweep must re-read container_status after acquiring lock"
    );
    assert_eq!(runtime.running_profiles_count(), 1);
    assert_eq!(runtime.list_containers_count(), 1);
}

#[test]
fn full_error_and_wait_notice_name_worktree_and_checkout_holders_and_handle_status_errors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("barge-state");
    let mount = temp.path().join("builds-vol");
    fs::create_dir_all(&mount).expect("mkdir mount");
    let os = Arc::new(FakeOs::with_volume(
        &mount,
        "11111111-1111-1111-1111-111111111111",
        100 * 1024 * 1024 * 1024,
    ));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let barge = Barge::open_with(&state_dir, os, clock).expect("open barge");

    barge
        .register_volume(
            barge::VolumeRegistration::new("Builds", mount.clone())
                .uuid(Some("11111111-1111-1111-1111-111111111111"))
                .reserve_bytes(0)
                .floor_bytes(0),
        )
        .expect("register volume");
    barge
        .set_layout(
            barge::Class::Worktrees,
            barge::Placement {
                volume: "Builds".to_owned(),
                path: "worktrees".to_owned(),
                absent: barge::Absent::Fail,
            },
        )
        .expect("set layout");

    let origin = temp.path().join("origin");
    fs::create_dir_all(&origin).expect("mkdir origin");
    let run_git = |args: &[&str]| -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&origin)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("run git");
        assert!(output.status.success(), "git failed");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    run_git(&["init", "--quiet", "-b", "main"]);
    fs::write(origin.join("README.md"), "ok\n").expect("write readme");
    run_git(&["add", "-A"]);
    run_git(&["commit", "--quiet", "-m", "base"]);
    let base = run_git(&["rev-parse", "HEAD"]);
    let canonical_origin = fs::canonicalize(&origin).expect("canonical origin");
    let repo_id = canonical_origin.to_string_lossy().to_ascii_lowercase();
    fs::write(
        state_dir.join("worktree-pools.json"),
        json!({
            "schema": barge::worktree::POOLS_SCHEMA,
            "pools": [{
                "repo": repo_id,
                "origin": canonical_origin.to_string_lossy(),
                "warm": 1,
                "max": 2
            }]
        })
        .to_string(),
    )
    .expect("write pools");
    fs::write(
        state_dir.join("container-profiles.json"),
        json!({ "profiles": [{ "name": "dev", "max": 3 }] }).to_string(),
    )
    .expect("write container-profiles.json");

    let wt_lease = barge
        .worktree_lease(
            barge::worktree::LeaseRequest {
                repo: canonical_origin.to_string_lossy().into_owned(),
                base,
                base_name: Some("main".to_owned()),
                branch: "task/holder-names".to_owned(),
                request: "req-holder-1".to_owned(),
                label: None,
            },
            Duration::ZERO,
        )
        .expect("lease worktree");

    // Also verify resolve_container_owner matches the worktree lease and falls back for plain checkouts.
    let wt_owner =
        resolve_container_owner(&barge, Path::new(&wt_lease.path), temp.path()).expect("wt owner");
    assert_eq!(
        wt_owner,
        ContainerOwner::Worktree(wt_lease.lease_id.clone())
    );

    let plain_checkout = temp.path().join("plain-checkout");
    let retained_checkout = temp.path().join("retained-checkout");
    let interactive_checkout = temp.path().join("interactive-checkout");
    let waiter_checkout = temp.path().join("waiter-checkout");
    for dir in [
        &plain_checkout,
        &retained_checkout,
        &interactive_checkout,
        &waiter_checkout,
    ] {
        fs::create_dir_all(dir).expect("mkdir checkout");
    }
    let canonical_plain = fs::canonicalize(&plain_checkout).expect("canonical plain");
    let canonical_retained = fs::canonicalize(&retained_checkout).expect("canonical retained");
    assert_eq!(
        resolve_container_owner(&barge, &plain_checkout, temp.path()).expect("plain owner"),
        ContainerOwner::Checkout(canonical_plain.clone())
    );

    let wt_req = ContainerLeaseRequest {
        profile: "dev".to_owned(),
        project: "proj-wt".to_owned(),
        owner: ContainerOwner::Worktree(wt_lease.lease_id.clone()),
        class: ContainerClass::Worker,
        hold: true,
        wait: None,
    };
    let _wt_container_lease = match barge.container_lease(&wt_req).expect("wt container lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected wt container lease"),
    };

    let checkout_req = worker_request("dev", "proj-checkout", &canonical_plain, true);
    let _checkout_lease = match barge
        .container_lease(&checkout_req)
        .expect("checkout lease")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected checkout lease"),
    };

    let retained_req = worker_request("dev", "proj-retained", &canonical_retained, true);
    let retained_lease = match barge
        .container_lease(&retained_req)
        .expect("retained lease")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected retained lease"),
    };
    drop(retained_lease);

    let interactive_req = ContainerLeaseRequest {
        profile: "dev".to_owned(),
        project: "proj-interactive".to_owned(),
        owner: ContainerOwner::Checkout(
            fs::canonicalize(&interactive_checkout).expect("canonical interactive"),
        ),
        class: ContainerClass::Interactive,
        hold: false,
        wait: None,
    };
    let _interactive_lease = match barge
        .container_lease(&interactive_req)
        .expect("interactive lease")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected interactive lease"),
    };

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_teardown_result(
        "dev",
        "proj-retained",
        Err("simulated teardown failure".to_owned()),
    );

    let waiter_req = worker_request("dev", "proj-waiter", &waiter_checkout, false);
    let opts = LeaseAcquireOptions::new(Duration::from_millis(30), Duration::from_millis(15));
    let err = acquire_container_lease(Some(&barge), &runtime, &waiter_req, &opts)
        .expect_err("full pool refuses with holder diagnostics");
    let LeaseError::Full(full) = &err else {
        panic!("expected Full error, got {err:?}");
    };
    let projects: Vec<&str> = full.holders.iter().map(|h| h.project.as_str()).collect();
    assert_eq!(projects, vec!["proj-checkout", "proj-retained", "proj-wt"]);
    assert_eq!(full.holders[0].owner, canonical_plain.display().to_string());
    assert_eq!(full.holders[0].ended_reason, None);
    assert_eq!(
        full.holders[1].owner,
        canonical_retained.display().to_string()
    );
    assert_eq!(
        full.holders[1].ended_reason,
        Some(ContainerEndReason::HoldReleased)
    );
    assert_eq!(full.holders[2].owner, wt_lease.path);
    assert!(!full.holders.iter().any(|h| h.project == "proj-interactive"));

    let msg = err.to_string();
    assert!(msg.contains("active holders:"), "{msg}");
    assert!(msg.contains("ended: hold_released"), "{msg}");

    assert_eq!(
        describe_container_owner(
            &barge,
            &ContainerOwner::Worktree("missing-wt-id".to_owned())
        ),
        "worktree:missing-wt-id"
    );

    // Corrupt state returns empty holders rather than panicking or masking Full.
    fs::write(
        state_dir.join("container-leases").join("corrupt.json"),
        "{not valid json",
    )
    .expect("write corrupt lease");
    assert!(resolve_worker_slot_holders(&barge, "dev").is_empty());
}

#[test]
fn short_budget_full_runs_first_full_sweep_before_timing_out() {
    for budget in [Duration::ZERO, Duration::from_millis(20)] {
        let fixture = BargeFixture::new();
        fixture.declare_profiles(&[("dev", 1)]);
        let checkout = fixture._temp.path().join("wt-short-budget");
        fs::create_dir_all(&checkout).expect("mkdir");

        let held_req = worker_request("dev", "proj-held", &checkout, true);
        let _held_lease = match fixture.barge.container_lease(&held_req).expect("lease") {
            ContainerLeaseOutcome::Leased(lease) => lease,
            _ => panic!("expected held lease"),
        };

        let runtime = FakeLeaseRuntime::new(&["dev"]);
        runtime.set_containers(
            "dev",
            vec![ObservedContainer::new("orphan-app-1")
                .with_project("orphan-short-proj")
                .with_barge_lease("stale-orphan-id")
                .with_owner_path(&checkout)],
        );
        runtime.set_teardown_result("dev", "orphan-short-proj", Ok(TeardownOutcome::ok(1)));

        let second_req = worker_request("dev", "proj-second", &checkout, false);
        let opts = LeaseAcquireOptions::new(budget, Duration::from_millis(100));
        let err = acquire_container_lease(Some(&fixture.barge), &runtime, &second_req, &opts)
            .expect_err("short budget still times out when held slot stays occupied");
        assert!(err.to_string().contains("proj-held"), "{err}");
        assert_eq!(runtime.running_profiles_count(), 1);
        assert_eq!(runtime.list_containers_count(), 1);
        let teardowns = runtime.teardown_calls();
        assert_eq!(teardowns.len(), 1);
        assert_eq!(teardowns[0].project, "orphan-short-proj");
    }
}

#[test]
fn ended_only_sweep_reclaims_lease_ending_during_final_later_wait_slice() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let checkout = fixture._temp.path().join("wt-final-slice");
    fs::create_dir_all(&checkout).expect("mkdir");
    let marker_checkout = fixture._temp.path().join("wt-final-slice-marker");
    fs::create_dir_all(&marker_checkout).expect("mkdir marker");

    let first_req = worker_request("dev", "proj-first", &checkout, true);
    let first_lease = match fixture.barge.container_lease(&first_req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected first lease"),
    };
    let marker_req = worker_request("dev", "proj-marker", &marker_checkout, true);
    let marker_lease = match fixture
        .barge
        .container_lease(&marker_req)
        .expect("marker lease")
    {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected marker lease"),
    };

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_teardown_result(
        "dev",
        "proj-marker",
        Err("keep marker lease occupied through the final wait slice".to_owned()),
    );
    runtime.drop_lease_on_list_containers(marker_lease);
    runtime.drop_lease_on_running_profiles_call(2, first_lease);
    runtime.set_teardown_result("dev", "proj-first", Ok(TeardownOutcome::ok(1)));
    let second_req = worker_request("dev", "proj-second", &checkout, false);
    let opts = LeaseAcquireOptions::new(Duration::from_millis(1200), Duration::from_millis(400));

    let acquired = acquire_container_lease(Some(&fixture.barge), &runtime, &second_req, &opts)
        .expect("final later wait slice reclaims newly ended lease before timing out");
    assert!(matches!(
        acquired,
        LeaseAcquireOutcome::Leased(ref lease) if lease.project() == "proj-second"
    ));

    assert_eq!(runtime.list_containers_count(), 1);
    assert_eq!(runtime.running_profiles_count(), 3);
    let teardowns = runtime.teardown_calls();
    assert_eq!(teardowns.len(), 3);
    assert_eq!(
        teardowns
            .iter()
            .filter(|teardown| teardown.project == "proj-marker")
            .count(),
        2
    );
    let first_teardown = teardowns
        .iter()
        .find(|teardown| teardown.project == "proj-first")
        .expect("final EndedOnly sweep tears down newly ended first lease");
    assert!(!first_teardown.remove_volumes);
}

#[test]
fn hold_existing_lease_renews_released_hold_and_leaves_foreign_or_missing_alone() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let checkout_a = fixture._temp.path().join("checkout-a");
    let checkout_b = fixture._temp.path().join("checkout-b");
    fs::create_dir_all(&checkout_a).expect("mkdir a");
    fs::create_dir_all(&checkout_b).expect("mkdir b");
    let owner_a = ContainerOwner::Checkout(fs::canonicalize(&checkout_a).expect("canonical a"));
    let owner_b = ContainerOwner::Checkout(fs::canonicalize(&checkout_b).expect("canonical b"));

    // No lease yet -> None.
    assert!(
        hold_existing_lease(&fixture.barge, "dev", "proj-a", &owner_a)
            .expect("missing")
            .is_none()
    );

    // Reserve with a hold, then drop the hold -> HoldReleased.
    let req = worker_request("dev", "proj-a", &checkout_a, true);
    let first = match fixture.barge.container_lease(&req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease"),
    };
    let first_id = first.id().to_owned();
    drop(first);

    // Different owner cannot hold it.
    assert!(
        hold_existing_lease(&fixture.barge, "dev", "proj-a", &owner_b)
            .expect("foreign owner")
            .is_none()
    );

    // Same owner renews it under a fresh ID without tearing down the stack.
    let renewed = hold_existing_lease(&fixture.barge, "dev", "proj-a", &owner_a)
        .expect("renew")
        .expect("renewed lease");
    assert_ne!(renewed.id(), first_id);
    assert!(renewed.is_held());
    assert_eq!(
        find_lease(&fixture.barge, "dev", "proj-a")
            .expect("find")
            .expect("present")
            .ended,
        None
    );
}

#[test]
fn return_lease_helpers_are_idempotent() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let checkout = fixture._temp.path().join("wt-return");
    fs::create_dir_all(&checkout).expect("mkdir");

    let req = worker_request("dev", "proj-return", &checkout, false);
    let lease = match fixture.barge.container_lease(&req).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        _ => panic!("expected lease"),
    };
    let lease_id = lease.id().to_owned();
    drop(lease);

    assert!(return_lease_for_project(Some(&fixture.barge), "dev", "proj-return").expect("first"));
    assert!(
        !return_lease_for_project(Some(&fixture.barge), "dev", "proj-return")
            .expect("second is idempotent")
    );
    assert!(!return_lease_for_project(None, "dev", "proj-return").expect("unmanaged is no-op"));

    return_lease_by_id(Some(&fixture.barge), &lease_id).expect("already returned is ok");
    return_lease_by_id(None, &lease_id).expect("unmanaged is ok");
}

#[test]
fn class_resolution_and_ci_value_parsing() {
    assert_eq!(
        resolve_container_class(ContainerClassContext::new()),
        ContainerClass::Interactive
    );
    for ctx in [
        ContainerClassContext::new().worktree(true),
        ContainerClassContext::new().ephemeral(true),
        ContainerClassContext::new().ci(true),
        ContainerClassContext::new().detached_worker(true),
        ContainerClassContext::new().release_builder(true),
    ] {
        assert_eq!(resolve_container_class(ctx), ContainerClass::Worker);
    }

    assert!(!is_ci_env_value(None));
    assert!(!is_ci_env_value(Some("")));
    assert!(!is_ci_env_value(Some("  ")));
    assert!(!is_ci_env_value(Some("0")));
    assert!(!is_ci_env_value(Some("false")));
    assert!(!is_ci_env_value(Some("FALSE")));
    assert!(is_ci_env_value(Some("1")));
    assert!(is_ci_env_value(Some("true")));
    assert!(is_ci_env_value(Some("yes")));
}

#[test]
fn checkout_lease_record_round_trips_and_rejects_path_traversal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");

    assert_eq!(BARGE_LEASE_LABEL, "barge.lease");
    assert_eq!(recorded_lease(&record_dir, "dev", "app"), None);
    record_lease(&record_dir, "dev", "app", None).expect("clear absent record");
    assert!(
        !record_dir.exists(),
        "clearing an absent record creates no store"
    );

    record_lease(&record_dir, "dev", "app", Some("lease_abc-123")).expect("write record");
    assert_eq!(
        recorded_lease(&record_dir, "dev", "app").as_deref(),
        Some("lease_abc-123")
    );
    assert_eq!(
        lease_record_path(&record_dir, "dev", "app"),
        Some(record_dir.join("dev.app"))
    );

    // Atomic overwrite replaces the previous ID cleanly.
    record_lease(&record_dir, "dev", "app", Some("lease_def-456")).expect("overwrite record");
    assert_eq!(
        recorded_lease(&record_dir, "dev", "app").as_deref(),
        Some("lease_def-456")
    );

    // Clearing removes the file and is idempotent.
    record_lease(&record_dir, "dev", "app", None).expect("clear record");
    assert_eq!(recorded_lease(&record_dir, "dev", "app"), None);
    record_lease(&record_dir, "dev", "app", None).expect("idempotent clear");

    // Path traversal and invalid segments are rejected.
    for (profile, project) in [
        ("", "app"),
        ("dev", ""),
        (".", "app"),
        ("..", "app"),
        ("dev", ".."),
        ("../escape", "app"),
        ("dev", "sub/dir"),
        ("dev", "sub\\dir"),
        ("dev\0x", "app"),
        ("a..b", "app"),
    ] {
        assert_eq!(lease_record_path(&record_dir, profile, project), None);
        assert_eq!(recorded_lease(&record_dir, profile, project), None);
        assert!(matches!(
            record_lease(&record_dir, profile, project, Some("lease-1")),
            Err(LeaseError::InvalidInput(_))
        ));
    }

    // Invalid lease IDs are rejected on write and ignored on read.
    for bad_id in ["", "   ", "has space", "../bad", "bad/id"] {
        assert!(matches!(
            record_lease(&record_dir, "dev", "app", Some(bad_id)),
            Err(LeaseError::InvalidInput(_))
        ));
    }
    fs::write(record_dir.join("dev.app"), "invalid id with spaces\n").expect("write corrupt");
    assert_eq!(recorded_lease(&record_dir, "dev", "app"), None);
}

#[test]
fn checkout_lease_record_reads_and_clears_absence_without_creating_a_gate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    fs::write(record_dir.join("dev.app"), "lease-existing").expect("write lease record");
    fs::set_permissions(&record_dir, fs::Permissions::from_mode(0o555))
        .expect("make record directory read-only");

    let existing = recorded_lease(&record_dir, "dev", "app");
    let clear_absent = record_lease(&record_dir, "dev", "missing", None);
    let gate_created =
        record_dir.join("app.lock").exists() || record_dir.join("missing.lock").exists();
    fs::set_permissions(&record_dir, fs::Permissions::from_mode(0o700))
        .expect("restore record directory permissions");

    assert_eq!(existing.as_deref(), Some("lease-existing"));
    assert!(clear_absent.is_ok());
    assert!(!gate_created, "read and absent clear do not create a gate");
}

#[test]
fn absent_colliding_lease_clear_does_not_create_an_environment_gate() {
    for (profile, project, gate_project) in [("lock", "lock", "lock"), ("app", "lock", "app")] {
        let temp = tempfile::tempdir().expect("tempdir");
        let record_dir = temp.path().join("records");
        fs::create_dir(&record_dir).expect("create record directory");
        let gate_path = record_dir.join(format!("{gate_project}.lock"));

        record_lease(&record_dir, profile, project, None).expect("clear absent colliding record");

        assert!(!gate_path.exists(), "absent clear must not create a gate");
    }
}

#[test]
fn colliding_lease_records_preserve_environment_gate_inodes() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    for (profile, project, gate_project) in [("lock", "lock", "lock"), ("app", "lock", "app")] {
        let temp = tempfile::tempdir().expect("tempdir");
        let record_dir = temp.path().join("records");
        fs::create_dir(&record_dir).expect("create record directory");
        let store = RecordStore::new(&record_dir);
        let scope = Scope::new(gate_project, Path::new("/checkout"), None)
            .expect("valid environment scope");
        drop(store.try_lock(&scope).expect("take environment gate"));

        let gate_path = record_dir.join(format!("{gate_project}.lock"));
        let original_inode = fs::metadata(&gate_path).expect("gate metadata").ino();
        let legacy_path = record_dir.join(format!("{profile}.{project}"));
        let lease_path = lease_record_path(&record_dir, profile, project).unwrap();
        assert_eq!(
            lease_record_path(&record_dir, profile, project),
            Some(
                record_dir
                    .join(".barge-lease-records")
                    .join(format!("{profile}.{project}"))
            )
        );

        // Simulate a lease record written by the earlier flat-path API.
        fs::write(&legacy_path, "lease-old").expect("write prior lease record");
        assert_eq!(
            recorded_lease(&record_dir, profile, project).as_deref(),
            Some("lease-old")
        );
        assert!(
            !lease_path.exists(),
            "the legacy ID is read through the API until the canonical sidecar is written"
        );
        record_lease(&record_dir, profile, project, Some("lease-new"))
            .expect("publish colliding lease record in sidecar");
        assert_eq!(
            recorded_lease(&record_dir, profile, project).as_deref(),
            Some("lease-new")
        );
        assert_eq!(fs::read_to_string(&lease_path).unwrap(), "lease-new");
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("environment lock bytes remain unchanged"),
            "lease-old"
        );
        assert_eq!(
            fs::metadata(&gate_path).expect("gate still exists").ino(),
            original_inode
        );
        record_lease(&record_dir, profile, project, None).expect("clear colliding lease record");
        assert_eq!(recorded_lease(&record_dir, profile, project), None);
        assert!(!lease_path.exists(), "cleared public lease path is absent");
        assert_eq!(
            fs::read_to_string(&legacy_path).expect("environment lock bytes remain unchanged"),
            "lease-old"
        );
        assert_eq!(
            fs::metadata(&gate_path).expect("gate remains").ino(),
            original_inode
        );
        assert!(store
            .try_lock(&scope)
            .expect("gate remains usable")
            .is_some());
    }
}

#[test]
fn lease_json_collision_preserves_environment_records_and_blocks_transitions() {
    use crate::environment::{
        BackendTarget, EngineRecord, EnvironmentRecord, EnvironmentState, Lifecycle, RecordStore,
        Retention, Scope,
    };
    use crate::BackendId;

    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let store = RecordStore::new(&record_dir);
    let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
    let environment_record = EnvironmentRecord::new(
        1,
        Lifecycle::Active,
        Some("render".to_owned()),
        BackendTarget::new(&BackendId::colima_nerdctl(), "fixture", "test")
            .expect("valid backend target"),
        EngineRecord::new("barge.environment.v1", Retention::Held, "app"),
    );
    {
        let mut admission = store
            .try_lock(&scope)
            .expect("admit environment record")
            .unwrap();
        admission
            .write(&environment_record)
            .expect("write environment record");
    }

    assert_eq!(recorded_lease(&record_dir, "app", "json"), None);
    assert!(matches!(
        record_lease(&record_dir, "app", "json", Some("lease-new")),
        Err(LeaseError::Io { .. })
    ));
    record_lease(&record_dir, "app", "json", None).expect("clear is a no-op for environment data");
    assert_eq!(store.read(&scope).unwrap(), Some(environment_record));
    assert!(store.try_lock(&scope).unwrap().is_some());
}

#[test]
fn json_shaped_legacy_ids_are_preserved_as_environment_data() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    for value in ["123", "true", "null"] {
        let temp = tempfile::tempdir().expect("tempdir");
        let record_dir = temp.path().join("records");
        fs::create_dir(&record_dir).expect("create record directory");
        let store = RecordStore::new(&record_dir);
        let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
        let environment_path = record_dir.join("app.json");
        let public_lease_path = lease_record_path(&record_dir, "app", "json").unwrap();
        fs::write(&environment_path, value).expect("write JSON-shaped legacy value");

        assert_eq!(recorded_lease(&record_dir, "app", "json"), None);
        assert!(store.read(&scope).is_err());
        assert!(matches!(
            record_lease(&record_dir, "app", "json", Some(value)),
            Err(LeaseError::Io { .. })
        ));
        record_lease(&record_dir, "app", "json", None)
            .expect("clear leaves JSON-shaped environment data alone");

        assert_eq!(fs::read(&environment_path).unwrap(), value.as_bytes());
        assert!(!public_lease_path.exists());
        assert!(store.read(&scope).is_err());
        assert!(!store.busy(&scope).unwrap());
    }
}

#[test]
fn cleared_lease_marker_does_not_mask_a_later_environment_record() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let store = RecordStore::new(&record_dir);
    let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
    let environment_path = record_dir.join("app.json");
    let public_lease_path = lease_record_path(&record_dir, "app", "json").unwrap();

    record_lease(&record_dir, "app", "json", Some("lease-old")).expect("publish initial lease");
    record_lease(&record_dir, "app", "json", None).expect("clear initial lease");
    fs::write(&environment_path, b"null").expect("write corrupt environment record");

    assert!(store.read(&scope).is_err());
    assert!(matches!(
        record_lease(&record_dir, "app", "json", Some("lease-new")),
        Err(LeaseError::Io { .. })
    ));
    record_lease(&record_dir, "app", "json", None)
        .expect("clear is a no-op while environment data occupies the path");

    assert_eq!(fs::read(&environment_path).unwrap(), b"null");
    assert!(!public_lease_path.exists());
    assert!(store.read(&scope).is_err());
}

#[test]
fn environment_json_overrides_an_active_collision_sidecar_until_cleared() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let store = RecordStore::new(&record_dir);
    let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
    let environment_path = record_dir.join("app.json");
    let public_lease_path = lease_record_path(&record_dir, "app", "json").unwrap();

    record_lease(&record_dir, "app", "json", Some("lease-old")).expect("publish lease");
    fs::write(&environment_path, b"null").expect("write corrupt environment record");

    assert_eq!(recorded_lease(&record_dir, "app", "json"), None);
    assert!(store.read(&scope).is_err());
    assert!(store.busy(&scope).unwrap());
    assert!(matches!(
        record_lease(&record_dir, "app", "json", Some("lease-new")),
        Err(LeaseError::Io { .. })
    ));
    record_lease(&record_dir, "app", "json", None).expect("clear active sidecar");

    assert_eq!(fs::read(&environment_path).unwrap(), b"null");
    assert!(!public_lease_path.exists());
    assert!(store.read(&scope).is_err());
    assert!(!store.busy(&scope).unwrap());
}

#[test]
fn legacy_flat_lease_id_is_preserved_when_the_sidecar_becomes_canonical() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let store = RecordStore::new(&record_dir);
    let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
    let environment_path = record_dir.join("app.json");
    let public_lease_path = lease_record_path(&record_dir, "app", "json").unwrap();
    fs::write(&environment_path, b"lease-old").expect("write legacy flat lease ID");

    record_lease(&record_dir, "app", "json", Some("lease-new"))
        .expect("publish new lease without deleting ambiguous flat bytes");
    assert_eq!(fs::read_to_string(&public_lease_path).unwrap(), "lease-new");
    assert_eq!(fs::read(&environment_path).unwrap(), b"lease-old");
    assert!(store.read(&scope).is_err());

    record_lease(&record_dir, "app", "json", None).expect("clear sidecar lease");
    assert!(!public_lease_path.exists());
    assert_eq!(fs::read(&environment_path).unwrap(), b"lease-old");
    assert_eq!(recorded_lease(&record_dir, "app", "json"), None);
    assert!(store.read(&scope).is_err());
}

#[test]
fn lease_record_in_environment_json_path_keeps_environment_admission_safe() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let store = RecordStore::new(&record_dir);
    let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
    let public_lease_path = lease_record_path(&record_dir, "app", "json").unwrap();

    record_lease(&record_dir, "app", "json", Some("lease-old"))
        .expect("write lease into an unused colliding path");
    assert!(!record_dir.join("app.json").exists());
    assert_eq!(fs::read_to_string(&public_lease_path).unwrap(), "lease-old");
    assert_eq!(
        recorded_lease(&record_dir, "app", "json").as_deref(),
        Some("lease-old")
    );
    assert_eq!(store.read(&scope).unwrap(), None);
    assert!(store.busy(&scope).unwrap());
    assert!(store.try_lock(&scope).unwrap().is_none());

    record_lease(&record_dir, "app", "json", Some("lease-new"))
        .expect("update colliding lease record");
    assert_eq!(fs::read_to_string(&public_lease_path).unwrap(), "lease-new");
    assert_eq!(
        recorded_lease(&record_dir, "app", "json").as_deref(),
        Some("lease-new")
    );
    record_lease(&record_dir, "app", "json", None).expect("remove lease record");
    assert!(!public_lease_path.exists());
    assert_eq!(store.read(&scope).unwrap(), None);
    assert!(store.try_lock(&scope).unwrap().is_some());
}

#[test]
fn colliding_lease_sidecar_recovers_after_an_interrupted_stage() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    record_lease(&record_dir, "app", "json", Some("lease-old")).expect("publish old lease");

    let sidecar_dir = record_dir.join(".barge-lease-records");
    let sidecar = sidecar_dir.join("app.json");
    fs::write(
        sidecar_dir.join(".barge-record-interrupted.tmp"),
        b"barge-lease-record/v1\nactive\nlease-partial",
    )
    .expect("simulate an abandoned partial stage");
    assert_eq!(
        recorded_lease(&record_dir, "app", "json").as_deref(),
        Some("lease-old")
    );

    fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o622))
        .expect("make prior record invalid for replacement");
    assert!(record_lease(&record_dir, "app", "json", Some("lease-new")).is_err());
    fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o600))
        .expect("restore private record mode");
    assert_eq!(
        recorded_lease(&record_dir, "app", "json").as_deref(),
        Some("lease-old")
    );

    record_lease(&record_dir, "app", "json", Some("lease-new"))
        .expect("publish complete replacement after recovery");
    assert_eq!(
        recorded_lease(&record_dir, "app", "json").as_deref(),
        Some("lease-new")
    );
}

#[test]
fn mixed_case_lease_paths_follow_filesystem_case_sensitivity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let probe = record_dir.join("CaseProbe");
    fs::write(&probe, b"probe").expect("write case probe");
    let case_sensitive = !record_dir.join("caseprobe").exists();
    fs::remove_file(probe).expect("remove case probe");

    let canonical_gate = record_dir.join("app.lock");
    fs::write(&canonical_gate, b"stable gate bytes").expect("seed canonical gate");
    let gate_inode = fs::metadata(&canonical_gate).expect("gate metadata").ino();
    let public_lease_path = lease_record_path(&record_dir, "App", "lock").unwrap();
    record_lease(&record_dir, "App", "lock", Some("lease-case"))
        .expect("write mixed-case lease path");
    assert_eq!(
        fs::read_to_string(&public_lease_path).unwrap(),
        "lease-case"
    );
    assert_eq!(
        recorded_lease(&record_dir, "App", "lock").as_deref(),
        Some("lease-case")
    );

    if case_sensitive {
        assert!(!record_dir.join("App.lock").exists());
        assert_eq!(fs::read(&canonical_gate).unwrap(), b"stable gate bytes");
    } else {
        assert_eq!(
            fs::read(&canonical_gate).unwrap(),
            b"stable gate bytes",
            "case-insensitive aliases use a sidecar without changing the gate"
        );
    }
    assert_eq!(fs::metadata(&canonical_gate).unwrap().ino(), gate_inode);

    record_lease(&record_dir, "App", "lock", None).expect("clear mixed-case lease path");
    assert_eq!(recorded_lease(&record_dir, "App", "lock"), None);
    assert!(!public_lease_path.exists());
    assert_eq!(fs::read(&canonical_gate).unwrap(), b"stable gate bytes");
}

#[test]
fn lease_holds_lock_collision_refuses_live_hold_and_preserves_inode() {
    use crate::environment::{EnvironmentState, RecordStore, Scope};

    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let store = RecordStore::new(&record_dir);
    let scope = Scope::new("app", Path::new("/checkout"), None).expect("valid scope");
    let mut admission = store.try_lock(&scope).expect("admit hold").unwrap();
    let hold = admission.hold().expect("create live hold");
    drop(admission);

    let holds_path = record_dir.join("app.holds.lock");
    let public_lease_path = lease_record_path(&record_dir, "app", "holds.lock").unwrap();
    let original_inode = fs::metadata(&holds_path).expect("hold metadata").ino();
    assert!(matches!(
        record_lease(&record_dir, "app", "holds.lock", Some("lease-live")),
        Err(LeaseError::Io { .. })
    ));
    assert!(store.busy(&scope).unwrap());
    drop(hold);

    record_lease(&record_dir, "app", "holds.lock", Some("lease-id"))
        .expect("write lease into idle hold lock");
    assert_eq!(fs::read_to_string(&public_lease_path).unwrap(), "lease-id");
    assert_eq!(
        recorded_lease(&record_dir, "app", "holds.lock").as_deref(),
        Some("lease-id")
    );
    record_lease(&record_dir, "app", "holds.lock", None).expect("clear lease in place");
    assert!(!public_lease_path.exists());
    assert_eq!(fs::read(&holds_path).unwrap(), b"");
    assert_eq!(
        fs::metadata(&holds_path).expect("hold file remains").ino(),
        original_inode
    );
    assert!(!store.busy(&scope).unwrap());
}

#[test]
fn checkout_lease_record_refuses_symlink_files_for_read_write_and_remove() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    let victim = temp.path().join("victim");
    fs::write(&victim, "lease-original").expect("write victim");
    symlink(&victim, record_dir.join("dev.app")).expect("link lease record");

    assert_eq!(recorded_lease(&record_dir, "dev", "app"), None);
    assert!(matches!(
        record_lease(&record_dir, "dev", "app", Some("lease-replacement")),
        Err(LeaseError::Io { .. })
    ));
    assert!(matches!(
        record_lease(&record_dir, "dev", "app", None),
        Err(LeaseError::Io { .. })
    ));
    assert_eq!(
        fs::read_to_string(victim).expect("read victim"),
        "lease-original"
    );
}

#[test]
fn colliding_lease_sidecar_still_refuses_a_symlink_at_its_public_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record_dir = temp.path().join("records");
    fs::create_dir(&record_dir).expect("create record directory");
    record_lease(&record_dir, "app", "json", Some("lease-active"))
        .expect("write colliding lease sidecar");
    let victim = temp.path().join("victim");
    fs::write(&victim, b"keep this file").expect("write victim");
    symlink(&victim, record_dir.join("app.json")).expect("link public lease path");

    assert_eq!(recorded_lease(&record_dir, "app", "json"), None);
    assert!(matches!(
        record_lease(&record_dir, "app", "json", Some("lease-replacement")),
        Err(LeaseError::Io { .. })
    ));
    assert!(matches!(
        record_lease(&record_dir, "app", "json", None),
        Err(LeaseError::Io { .. })
    ));
    assert_eq!(fs::read(victim).unwrap(), b"keep this file");
}

#[test]
fn checkout_lease_record_refuses_a_symlinked_record_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let target_dir = temp.path().join("target");
    fs::create_dir(&target_dir).expect("create target directory");
    fs::write(target_dir.join("dev.app"), "lease-original").expect("write target record");
    let record_dir = temp.path().join("records");
    symlink(&target_dir, &record_dir).expect("link record directory");

    assert_eq!(recorded_lease(&record_dir, "dev", "app"), None);
    assert!(matches!(
        record_lease(&record_dir, "dev", "app", Some("lease-replacement")),
        Err(LeaseError::Io { .. })
    ));
    assert!(matches!(
        record_lease(&record_dir, "dev", "app", None),
        Err(LeaseError::Io { .. })
    ));
    assert_eq!(
        fs::read_to_string(target_dir.join("dev.app")).expect("read target record"),
        "lease-original"
    );
}

#[test]
fn checkout_lease_record_refuses_a_symlink_above_the_record_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let target_root = temp.path().join("target");
    let target_dir = target_root.join("records");
    fs::create_dir_all(&target_dir).expect("create target records directory");
    fs::write(target_dir.join("dev.app"), "lease-original").expect("write target record");
    let linked_root = temp.path().join("linked");
    symlink(&target_root, &linked_root).expect("link record ancestor");
    let record_dir = linked_root.join("records");

    assert_eq!(recorded_lease(&record_dir, "dev", "app"), None);
    assert!(matches!(
        record_lease(&record_dir, "dev", "app", Some("lease-replacement")),
        Err(LeaseError::Io { .. })
    ));
    assert!(matches!(
        record_lease(&record_dir, "dev", "app", None),
        Err(LeaseError::Io { .. })
    ));
    assert_eq!(
        fs::read_to_string(target_dir.join("dev.app")).expect("read target record"),
        "lease-original"
    );
}

#[test]
fn profile_sweep_lock_path_sanitizes_unsafe_names_with_hash_fallback() {
    let dir = Path::new("/tmp/locks");
    assert_eq!(
        profile_sweep_lock_path(dir, "dev-1_2.3"),
        dir.join("dev-1_2.3.lock")
    );
    let weird = profile_sweep_lock_path(dir, "../weird/name");
    assert_eq!(weird.parent(), Some(dir));
    let filename = weird
        .file_name()
        .expect("filename")
        .to_str()
        .expect("utf-8");
    assert!(filename.ends_with(".lock"), "{filename}");
    assert!(!filename.contains('/'), "{filename}");
    assert_ne!(
        profile_sweep_lock_path(dir, "a/b"),
        profile_sweep_lock_path(dir, "a:b"),
        "distinct unsafe names must not collide"
    );
}
