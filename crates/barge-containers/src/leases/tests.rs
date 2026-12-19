use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use barge::container::{
    ContainerClass, ContainerEndReason, ContainerLease, ContainerLeaseOutcome,
    ContainerLeaseRequest, ContainerLiveness, ContainerOwner,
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

/// What the fake runtime reports for a stack: its containers, or why not.
type StackListing = Result<Vec<String>, String>;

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
    absent_profiles: Mutex<Vec<String>>,
    stacks: Mutex<BTreeMap<(String, String), StackListing>>,
    on_teardown: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
            absent_profiles: Mutex::new(Vec::new()),
            stacks: Mutex::new(BTreeMap::new()),
            on_teardown: Mutex::new(None),
        }
    }

    /// Configure the containers `(profile, project)` lists as present.
    fn set_stack(&self, profile: &str, project: &str, names: &[&str]) {
        self.stacks.lock().expect("stacks lock").insert(
            (profile.to_owned(), project.to_owned()),
            Ok(names.iter().map(|name| (*name).to_owned()).collect()),
        );
    }

    /// Make the runtime unable to list `(profile, project)`.
    fn set_stack_unavailable(&self, profile: &str, project: &str, reason: &str) {
        self.stacks.lock().expect("stacks lock").insert(
            (profile.to_owned(), project.to_owned()),
            Err(reason.to_owned()),
        );
    }

    /// Report `profile` as gone from the runtime, running or stopped.
    fn set_absent_profile(&self, profile: &str) {
        self.absent_profiles
            .lock()
            .expect("absent profiles lock")
            .push(profile.to_owned());
    }

    /// Run `hook` once, during the next teardown, before it reports.
    fn set_on_teardown(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_teardown.lock().expect("on_teardown lock") = Some(Box::new(hook));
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
    fn profile_exists(&self, profile: &str) -> Result<bool, LeaseError> {
        Ok(!self
            .absent_profiles
            .lock()
            .expect("absent profiles lock")
            .iter()
            .any(|absent| absent == profile))
    }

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

    fn project_containers(&self, profile: &str, project: &str) -> Result<Vec<String>, LeaseError> {
        match self
            .stacks
            .lock()
            .expect("stacks lock")
            .get(&(profile.to_owned(), project.to_owned()))
        {
            Some(Ok(names)) => Ok(names.clone()),
            Some(Err(reason)) => Err(LeaseError::runtime(reason.clone())),
            None => Ok(Vec::new()),
        }
    }

    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError> {
        let hook = self.on_teardown.lock().expect("on_teardown lock").take();
        if let Some(hook) = hook {
            hook();
        }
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
fn explicit_release_preserves_error_kinds_and_returns_only_after_teardown() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let checkout = fixture._temp.path().join("repo");
    fs::create_dir_all(&checkout).unwrap();
    let request = worker_request("dev", "project", &checkout, true);
    let ContainerLeaseOutcome::Leased(lease) = fixture.barge.container_lease(&request).unwrap()
    else {
        panic!("expected lease");
    };
    let id = lease.id().to_owned();
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let release = || release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &id);
    assert_eq!(release().unwrap_err().kind(), ErrorKind::Refused);
    // A live owner's remaining stack prevents release.
    runtime.set_stack("dev", "project", &["project-app"]);
    drop(lease);
    assert_eq!(release().unwrap_err().kind(), ErrorKind::Refused);
    // The owner's checkout is gone, so its ending is established.
    fs::remove_dir_all(&checkout).unwrap();
    let ended = fixture.barge.container_status().unwrap().remove(0);
    assert_eq!(ended.liveness, ContainerLiveness::Ended);
    let ending = ended.ended.expect("an ended owner records its ending");
    runtime.set_teardown_result("dev", "project", Err("teardown failed".into()));
    assert_eq!(release().unwrap_err().kind(), ErrorKind::Refused);
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);
    runtime.set_teardown_result("dev", "project", Ok(TeardownOutcome::ok(1)));
    release().unwrap();
    assert!(fixture.barge.container_status().unwrap().is_empty());
    assert_eq!(release().unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(runtime.teardown_calls().len(), 2);
    assert_eq!(
        runtime.teardown_calls()[1].remove_volumes,
        ending.remove_volumes,
        "teardown follows the recorded ending's volume policy"
    );
    assert_eq!(
        release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, "../bad")
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );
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
    let opts = LeaseAcquireOptions::new(Duration::from_millis(400), Duration::from_millis(25));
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

    fs::write(
        state_dir.join("container-profiles.json"),
        json!({ "profiles": [{ "name": "dev", "max": 3 }] }).to_string(),
    )
    .expect("write container-profiles.json");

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

    // A legacy worktree lease record still deserializes and formats as worktree:<id>.
    let leases_dir = state_dir.join("container-leases");
    fs::create_dir_all(&leases_dir).expect("mkdir container-leases");
    fs::write(
        leases_dir.join("legacy-wt-lease.json"),
        json!({
            "schema": "barge.container-lease/1",
            "id": "legacy-wt-lease",
            "profile": "dev",
            "project": "proj-wt",
            "owner": { "worktree": "wt-legacy-1" },
            "class": "worker",
            "hold": false
        })
        .to_string(),
    )
    .expect("write legacy container lease");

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
    runtime.set_teardown_result(
        "dev",
        "proj-wt",
        Err("simulated legacy teardown failure".to_owned()),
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
    assert_eq!(full.holders[2].owner, "worktree:wt-legacy-1");
    assert_eq!(
        full.holders[2].ended_reason,
        Some(ContainerEndReason::OwnerEnded)
    );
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
    use std::cell::Cell;
    use std::time::Instant;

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

    let now = Cell::new(Instant::now());
    let mut waits = Vec::new();
    let acquired = super::acquire::acquire_with(
        Some(&fixture.barge),
        &runtime,
        &second_req,
        &opts,
        &mut |_| {},
        || now.get(),
        |barge, attempt| {
            waits.push(attempt.wait);
            let mut probe = attempt.clone();
            probe.wait = None;
            let outcome = barge.container_lease(&probe)?;
            now.set(now.get() + attempt.wait.unwrap_or_default());
            Ok(outcome)
        },
    )
    .expect("final later wait slice reclaims newly ended lease before timing out");
    assert_eq!(
        waits,
        [
            Some(opts.wait_slice),
            Some(opts.wait_slice),
            Some(opts.wait_slice),
            None
        ]
    );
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

fn leased(fixture: &BargeFixture, request: &ContainerLeaseRequest) -> ContainerLease {
    match fixture.barge.container_lease(request).expect("lease") {
        ContainerLeaseOutcome::Leased(lease) => lease,
        other => panic!("expected lease, got {other:?}"),
    }
}

/// A reservation made for a checkout under its own parent folder.
struct Reserved {
    id: String,
    /// The lease handle. It is kept only when the reservation is held.
    handle: Option<ContainerLease>,
    parent: PathBuf,
    checkout: PathBuf,
}

fn reserve(
    fixture: &BargeFixture,
    name: &str,
    profile: &str,
    project: &str,
    held: bool,
) -> Reserved {
    let parent = fixture._temp.path().join(name);
    let checkout = parent.join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let handle = leased(fixture, &worker_request(profile, project, &checkout, held));
    let id = handle.id().to_owned();
    Reserved {
        id,
        handle: held.then_some(handle),
        parent,
        checkout,
    }
}

/// Make a checkout's owner undetermined: its parent folder is gone.
fn strand(reserved: &Reserved) {
    fs::remove_dir_all(&reserved.parent).unwrap();
}

fn confirmed() -> ReleaseOptions {
    ReleaseOptions {
        release_undetermined: true,
    }
}

fn teardown(profile: &str, project: &str, remove_volumes: bool) -> TeardownCall {
    TeardownCall {
        profile: profile.to_owned(),
        project: project.to_owned(),
        remove_volumes,
    }
}

#[test]
fn undetermined_owner_is_refused_by_default_and_released_only_on_confirmation() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "gone", "dev", "stranded", false);
    let owner = fs::canonicalize(&reserved.checkout).unwrap();
    strand(&reserved);

    let status = fixture.barge.container_status().unwrap();
    assert_eq!(status[0].liveness, ContainerLiveness::Undetermined);
    assert!(status[0].ended.is_none());
    assert!(!status[0].held);

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let refusal = release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id)
        .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    let message = refusal.to_string();
    assert!(
        message.contains("project stranded in profile dev"),
        "{message}"
    );
    assert!(message.contains(&owner.display().to_string()), "{message}");
    assert!(message.contains("parent folder is missing"), "{message}");
    assert!(runtime.teardown_calls().is_empty());
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);

    release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap();
    assert_eq!(
        runtime.teardown_calls(),
        vec![teardown("dev", "stranded", false)]
    );
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn undetermined_release_announces_its_stack_before_teardown() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "announced", "dev", "announced", false);
    let owner = fs::canonicalize(&reserved.checkout).unwrap();
    strand(&reserved);

    let announced = Arc::new(Mutex::new(Vec::<String>::new()));
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let seen_by_teardown = Arc::clone(&announced);
    runtime.set_on_teardown(move || {
        assert_eq!(
            seen_by_teardown.lock().unwrap().len(),
            1,
            "the release is announced before teardown"
        );
    });
    let sink = Arc::clone(&announced);
    let mut announce = move |line: &str| sink.lock().unwrap().push(line.to_owned());
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    release_container_announced(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
        &mut announce,
    )
    .unwrap();

    let lines = announced.lock().unwrap();
    assert_eq!(lines.len(), 1);
    for needle in [
        "undetermined container lease",
        "project announced in profile dev",
        owner.display().to_string().as_str(),
        "parent folder is missing",
        "Volumes are kept",
        "Its stack has no containers.",
        "older than this release can renew this lease without Barge seeing it",
    ] {
        assert!(
            lines[0].contains(needle),
            "missing {needle:?} in {:?}",
            lines[0]
        );
    }
    assert_eq!(
        runtime.teardown_calls(),
        vec![teardown("dev", "announced", false)]
    );
}

#[test]
fn live_owner_is_refused_even_when_undetermined_release_is_confirmed() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "live", "dev", "working", false);
    assert!(reserved.checkout.exists());
    let status = fixture.barge.container_status().unwrap();
    assert_eq!(status[0].liveness, ContainerLiveness::Live);

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let refusal = release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(runtime.teardown_calls().is_empty());
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);
}

#[test]
fn live_owner_with_a_released_hold_refuses_existing_containers_then_returns_empty_stack() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let mut reserved = reserve(&fixture, "released", "dev", "returning", true);
    drop(reserved.handle.take());

    let status = fixture.barge.container_status().unwrap();
    assert_eq!(status[0].liveness, ContainerLiveness::Live);
    assert_eq!(
        status[0].ended.map(|ending| ending.reason),
        Some(ContainerEndReason::HoldReleased)
    );
    assert!(!status[0].held);

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_stack("dev", "returning", &["stopped-container"]);
    let refusal = release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id)
        .unwrap_err();
    assert!(refusal.to_string().contains("stopped-container"));
    runtime.set_stack_unavailable("dev", "returning", "listing failed");
    let refusal = release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id)
        .unwrap_err();
    assert!(refusal.to_string().contains("listing failed"));
    runtime.set_stack("dev", "returning", &[]);
    release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap();
    assert!(runtime.teardown_calls().is_empty());
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn renewed_lease_during_sweep_is_not_returned() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let reserved = reserve(&fixture, "owner", "dev", "stack", false);
    let request = worker_request("dev", "stack", &reserved.checkout, true);
    fs::remove_dir(&reserved.checkout).unwrap();
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let account = fixture.barge.clone();
    let checkout = reserved.checkout.clone();
    let held = Arc::new(Mutex::new(None));
    let held_copy = Arc::clone(&held);
    runtime.set_on_teardown(move || {
        fs::create_dir(&checkout).unwrap();
        let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap()
        else {
            panic!("expected lease")
        };
        *held_copy.lock().unwrap() = Some(lease);
    });
    let report =
        sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new()).unwrap();
    assert!(report.returned_leases.is_empty());
    assert!(fixture.barge.container_status().unwrap()[0].held);
}

#[test]
fn hold_taken_during_teardown_keeps_reservation() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let reserved = reserve(&fixture, "owner", "dev", "stack", false);
    let request = worker_request("dev", "stack", &reserved.checkout, true);
    strand(&reserved);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let account = fixture.barge.clone();
    let held = Arc::new(Mutex::new(None));
    let held_copy = Arc::clone(&held);
    runtime.set_on_teardown(move || {
        let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap()
        else {
            panic!("expected lease")
        };
        *held_copy.lock().unwrap() = Some(lease);
    });
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    assert!(release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed()
    )
    .is_err());
    assert!(fixture.barge.container_status().unwrap()[0].held);
}

#[test]
fn live_released_hold_requires_running_profile_or_absence() {
    for missing in [false, true] {
        let fixture = BargeFixture::new();
        fixture.declare_profiles(&[("dev", 1)]);
        let mut reserved = reserve(&fixture, "owner", "dev", "stack", true);
        drop(reserved.handle.take());
        let runtime = FakeLeaseRuntime::new(&[]);
        if missing {
            runtime.set_absent_profile("dev");
        }
        let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
        let result =
            release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id);
        if missing {
            assert!(result.is_ok());
        } else {
            assert!(result.unwrap_err().to_string().contains("not running"));
        }
        assert!(runtime.teardown_calls().is_empty());
    }
}

#[test]
fn never_held_persistent_lease_can_be_released() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 1)]);
    let reserved = reserve(&fixture, "owner", "dev", "stack", false);
    fs::remove_dir(&reserved.checkout).unwrap();
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id).unwrap();
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn persistent_temporary_hold_blocks_release_and_sweep() {
    for undetermined in [false, true] {
        let fixture = BargeFixture::new();
        fixture.declare_profiles(&[("dev", 1)]);
        let reserved = reserve(&fixture, "owner", "dev", "held-stack", false);
        let request = worker_request("dev", "held-stack", &reserved.checkout, true);
        let held = leased(&fixture, &request);
        if undetermined {
            strand(&reserved);
        } else {
            fs::remove_dir(&reserved.checkout).unwrap();
        }
        let runtime = FakeLeaseRuntime::new(&["dev"]);
        let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
        let result = release_container_with_runtime_options(
            &fixture.barge,
            &runtime,
            &lock_dir,
            &reserved.id,
            confirmed(),
        );
        assert!(result.is_err());
        sweep_profile_leases(Some(&fixture.barge), &runtime, "dev", &SweepOptions::new()).unwrap();
        assert!(runtime.teardown_calls().is_empty());
        assert_eq!(fixture.barge.container_status().unwrap().len(), 1);
        drop(held);
    }
}

#[test]
fn ended_owner_with_a_held_lease_is_refused_until_the_hold_is_released() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let mut reserved = reserve(&fixture, "ended-held", "dev", "gone", true);
    fs::remove_dir(&reserved.checkout).unwrap();

    let status = fixture.barge.container_status().unwrap();
    assert_eq!(
        status[0].ended.map(|ending| ending.reason),
        Some(ContainerEndReason::OwnerEnded)
    );
    assert!(status[0].held, "a run holds the reservation");

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let refusal = release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id)
        .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(refusal.to_string().contains("holds it"), "{refusal}");
    assert!(
        runtime.teardown_calls().is_empty(),
        "a held stack is not torn down"
    );
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);

    drop(reserved.handle.take());
    release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id).unwrap();
    assert_eq!(
        runtime.teardown_calls(),
        vec![teardown("dev", "gone", true)]
    );
}

#[test]
fn held_undetermined_lease_is_refused_until_its_hold_is_released() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let mut reserved = reserve(&fixture, "held", "dev", "running", true);
    strand(&reserved);

    let status = fixture.barge.container_status().unwrap();
    assert_eq!(status[0].liveness, ContainerLiveness::Undetermined);
    assert!(status[0].held, "a run holds the reservation");

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let refusal = release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(refusal.to_string().contains("holds it"), "{refusal}");
    assert!(runtime.teardown_calls().is_empty());

    drop(reserved.handle.take());
    assert!(!fixture.barge.container_status().unwrap()[0].held);
    release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap();
    assert_eq!(runtime.teardown_calls().len(), 1);
}

#[test]
fn owner_renewing_during_undetermined_release_keeps_its_reservation() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "renewing", "dev", "returning", false);
    let renew_request = worker_request("dev", "returning", &reserved.checkout, false);
    strand(&reserved);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let state_dir = fixture.state_dir.clone();
    let folder = reserved.checkout.clone();
    let renewed_id = reserved.id.clone();
    runtime.set_on_teardown(move || {
        // The owner's folder returns and the owner renews the same project.
        fs::create_dir_all(&folder).unwrap();
        let owner = Barge::open_with(
            &state_dir,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1_700_000_000_000)),
        )
        .expect("reopen account");
        let ContainerLeaseOutcome::Leased(renewed) =
            owner.container_lease(&renew_request).expect("renew")
        else {
            panic!("expected renewal");
        };
        assert_eq!(renewed.id(), renewed_id, "renewal keeps the lease ID");
    });

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let refusal = release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(refusal.to_string().contains("renewed"), "{refusal}");
    assert_eq!(runtime.teardown_calls().len(), 1);
    let kept = fixture.barge.container_status().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].id, reserved.id);
    assert_eq!(kept[0].liveness, ContainerLiveness::Live);
}

#[test]
fn undetermined_renewal_during_release_wins_while_liveness_stays_undetermined() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "still-stranded", "dev", "stranded", false);
    let renew_request = worker_request("dev", "stranded", &reserved.checkout, false);
    strand(&reserved);
    let before = fixture.barge.container_status().unwrap()[0].revision;

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let state_dir = fixture.state_dir.clone();
    let renewed_id = reserved.id.clone();
    runtime.set_on_teardown(move || {
        // The owner renews while its folder is still missing, so the lease
        // stays undetermined and unheld. The renewal must still win.
        let owner = Barge::open_with(
            &state_dir,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1_700_000_000_000)),
        )
        .expect("reopen account");
        let ContainerLeaseOutcome::Leased(renewed) =
            owner.container_lease(&renew_request).expect("renew")
        else {
            panic!("expected renewal");
        };
        assert_eq!(renewed.id(), renewed_id, "renewal keeps the lease ID");
    });

    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let refusal = release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(refusal.to_string().contains("renewed"), "{refusal}");
    assert_eq!(runtime.teardown_calls().len(), 1);

    let kept = fixture.barge.container_status().unwrap();
    assert_eq!(kept.len(), 1, "the renewed reservation is kept");
    assert_eq!(kept[0].id, reserved.id);
    assert_eq!(kept[0].liveness, ContainerLiveness::Undetermined);
    assert!(kept[0].revision > before, "the renewal is recorded");
}

#[test]
fn return_and_renewal_are_serialised_by_the_account_lock() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "boundary", "dev", "racing", false);
    let request = worker_request("dev", "racing", &reserved.checkout, false);
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let state_dir = fixture.state_dir.clone();
    let renewal = std::thread::spawn(move || {
        // Renew only once the return holds the account lock, so the renewal
        // can do no more than wait for it.
        entered_rx.recv().expect("return started");
        let owner = Barge::open_with(
            &state_dir,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1_700_000_000_000)),
        )
        .expect("reopen account");
        match owner.container_lease(&request).expect("renew") {
            ContainerLeaseOutcome::Leased(lease) => lease.id().to_owned(),
            other => panic!("expected a lease, got {other:?}"),
        }
    });

    let expected = reserved.id.clone();
    fixture
        .barge
        .container_return_if(&reserved.id, |current| {
            assert_eq!(
                current.map(|lease| lease.id.as_str()),
                Some(expected.as_str())
            );
            entered_tx.send(()).expect("signal renewal");
            Ok(())
        })
        .unwrap();

    let renewed = renewal.join().expect("renewal thread");
    assert_ne!(
        renewed, reserved.id,
        "a renewal after the return starts a new reservation"
    );
    let status = fixture.barge.container_status().unwrap();
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].id, renewed);
}

#[test]
fn missing_profile_returns_its_ended_reservation_without_teardown() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "removed-profile", "dev", "old", false);
    fs::remove_dir(&reserved.checkout).unwrap();
    assert_eq!(
        fixture.barge.container_status().unwrap()[0]
            .ended
            .map(|ending| ending.reason),
        Some(ContainerEndReason::OwnerEnded)
    );

    let runtime = FakeLeaseRuntime::new(&[]);
    runtime.set_absent_profile("dev");
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id).unwrap();
    assert!(runtime.teardown_calls().is_empty());
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn stopped_profile_refuses_ended_and_confirmed_undetermined_leases() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);
    let ended = reserve(&fixture, "stopped-ended", "dev", "ended", false);
    fs::remove_dir(&ended.checkout).unwrap();
    let stranded = reserve(&fixture, "stopped-undetermined", "dev", "stranded", false);
    strand(&stranded);

    // `dev` exists but is stopped: it is not in the running list.
    let runtime = FakeLeaseRuntime::new(&[]);
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let refusal =
        release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &ended.id).unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(refusal.to_string().contains("not running"), "{refusal}");

    let refusal = release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &stranded.id,
        confirmed(),
    )
    .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(refusal.to_string().contains("not running"), "{refusal}");
    assert!(runtime.teardown_calls().is_empty());
    assert_eq!(fixture.barge.container_status().unwrap().len(), 2);
}

#[test]
fn container_status_reports_liveness_reason_and_hold_for_each_owner_state() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 4)]);
    let live = reserve(&fixture, "live-held", "dev", "live", true);
    let stranded = reserve(&fixture, "stranded", "dev", "stranded", false);
    strand(&stranded);

    let mut statuses = fixture.barge.container_status().unwrap();
    statuses.sort_by(|a, b| a.project.cmp(&b.project));
    let live_status = &statuses[0];
    assert_eq!(live_status.liveness, ContainerLiveness::Live);
    assert!(live_status.held);
    assert!(live_status.undetermined_reason.is_none());
    let live_json = serde_json::to_value(live_status).unwrap();
    assert_eq!(live_json["liveness"], "live");
    assert!(live_json.get("undetermined_reason").is_none());

    let stranded_status = &statuses[1];
    assert_eq!(stranded_status.liveness, ContainerLiveness::Undetermined);
    assert!(stranded_status.ended.is_none());
    assert!(!stranded_status.held);
    assert_eq!(
        stranded_status.undetermined_reason.as_deref(),
        Some("the checkout's parent folder is missing")
    );
    let stranded_json = serde_json::to_value(stranded_status).unwrap();
    assert_eq!(stranded_json["liveness"], "undetermined");
    assert_eq!(
        stranded_json["undetermined_reason"],
        "the checkout's parent folder is missing"
    );
    drop(live.handle);
}

#[test]
fn unconfirmed_refusal_names_the_stack_and_the_older_consumer_risk() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "named", "dev", "named", false);
    strand(&reserved);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_stack("dev", "named", &["named-web-1", "named-db-1"]);
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let refusal = release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id)
        .unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    let message = refusal.to_string();
    for needle in [
        "Its stack has 2 containers: named-web-1, named-db-1.",
        "keep its volumes",
        "older than this release can renew this lease without Barge seeing it",
        "Make sure nothing uses project named before you confirm.",
    ] {
        assert!(
            message.contains(needle),
            "missing {needle:?} in {message:?}"
        );
    }
    assert!(runtime.teardown_calls().is_empty());
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);
}

#[test]
fn stack_that_cannot_be_listed_does_not_block_a_confirmed_release() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "unlisted", "dev", "unlisted", false);
    strand(&reserved);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_stack_unavailable("dev", "unlisted", "engine busy");
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    let refusal = release_container_with_runtime(&fixture.barge, &runtime, &lock_dir, &reserved.id)
        .unwrap_err();
    assert!(
        refusal
            .to_string()
            .contains("Barge could not list its containers: engine busy."),
        "{refusal}"
    );

    release_container_with_runtime_options(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
    )
    .unwrap();
    assert_eq!(
        runtime.teardown_calls(),
        vec![teardown("dev", "unlisted", false)]
    );
    assert!(fixture.barge.container_status().unwrap().is_empty());
}

#[test]
fn undetermined_preview_names_owner_reason_and_stack_and_refuses_other_owners() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "preview", "dev", "preview", false);
    let owner = fs::canonicalize(&reserved.checkout).unwrap();
    strand(&reserved);
    let live = reserve(&fixture, "preview-live", "dev", "preview-live", false);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    runtime.set_stack("dev", "preview", &["preview-web-1"]);
    let preview =
        undetermined_release_preview_with_runtime(&fixture.barge, &runtime, &reserved.id).unwrap();
    assert_eq!(preview.id, reserved.id);
    assert_eq!(preview.project, "preview");
    assert_eq!(preview.profile, "dev");
    assert!(preview.owner.contains(&owner.display().to_string()));
    assert!(preview.reason.contains("parent folder is missing"));
    assert_eq!(
        preview.stack,
        StackContainers::Listed(vec!["preview-web-1".to_owned()])
    );

    let refusal =
        undetermined_release_preview_with_runtime(&fixture.barge, &runtime, &live.id).unwrap_err();
    assert_eq!(refusal.kind(), ErrorKind::Refused);
    assert!(
        refusal.to_string().contains("is not undetermined"),
        "{refusal}"
    );
}

/// The base library's repeat for a persistent request, run the way an older
/// consumer runs it: the owner and ending checks, then the same lease ID
/// returned with nothing written. The revision-aware library does not run this.
fn legacy_renew(account: &Barge, request: &ContainerLeaseRequest) -> Result<String, String> {
    let lease = account
        .container_status()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|entry| entry.profile == request.profile && entry.project == request.project)
        .ok_or_else(|| "no reservation".to_owned())?;
    if lease.owner != request.owner {
        return Err(format!("reserved by lease {}", lease.id));
    }
    if lease.ended.is_some() {
        return Err(format!(
            "lease {} has ended and needs to be returned",
            lease.id
        ));
    }
    Ok(lease.id)
}

/// A consumer on a Barge that predates renewal tracking renews during an
/// undetermined release. The renewal succeeds and writes nothing, so the release
/// still removes the reservation and tears down the stack with volumes kept.
/// This test pins that documented limit.
#[test]
fn older_consumer_renewal_during_undetermined_release_is_unseen_and_its_reservation_is_lost() {
    let fixture = BargeFixture::new();
    fixture.declare_profiles(&[("dev", 2)]);
    let reserved = reserve(&fixture, "legacy", "dev", "legacy", false);
    let old_request = worker_request("dev", "legacy", &reserved.checkout, false);
    strand(&reserved);

    let runtime = FakeLeaseRuntime::new(&["dev"]);
    let state_dir = fixture.state_dir.clone();
    let lease_id = reserved.id.clone();
    let renewal = Arc::new(Mutex::new(None::<Result<String, String>>));
    let recorded = Arc::clone(&renewal);
    runtime.set_on_teardown(move || {
        let older = Barge::open_with(
            &state_dir,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1_700_000_000_000)),
        )
        .expect("reopen account");
        let revision_before = older.container_status().unwrap()[0].revision;
        let result = legacy_renew(&older, &old_request);
        assert_eq!(
            result,
            Ok(lease_id),
            "the older consumer's renewal succeeds"
        );
        assert_eq!(
            older.container_status().unwrap()[0].revision,
            revision_before,
            "and the older library writes nothing"
        );
        *recorded.lock().unwrap() = Some(result);
    });

    let announced = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&announced);
    let mut announce = move |line: &str| sink.lock().unwrap().push(line.to_owned());
    let lock_dir = default_sweep_lock_dir(&fixture.state_dir);
    release_container_announced(
        &fixture.barge,
        &runtime,
        &lock_dir,
        &reserved.id,
        confirmed(),
        &mut announce,
    )
    .unwrap();

    assert_eq!(
        *renewal.lock().unwrap(),
        Some(Ok(reserved.id.clone())),
        "the older renewal ran during teardown"
    );
    assert_eq!(
        runtime.teardown_calls(),
        vec![teardown("dev", "legacy", false)],
        "the older consumer's stack is torn down with its volumes kept"
    );
    assert!(
        fixture.barge.container_status().unwrap().is_empty(),
        "the older consumer's reservation is lost"
    );
    let lines = announced.lock().unwrap();
    assert!(
        lines[0].contains("older than this release can renew this lease without Barge seeing it"),
        "{}",
        lines[0]
    );
}
