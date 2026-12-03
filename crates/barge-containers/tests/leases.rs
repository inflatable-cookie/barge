//! Bare-library acceptance test for `barge_containers::leases`.
//!
//! Runs with no `barged`, no `barge init`, and no CLI — only a temporary Barge
//! state directory and a fake `LeaseRuntime`.

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use barge::container::{ContainerClass, ContainerEndReason, ContainerLeaseRequest, ContainerOwner};
use barge::{Barge, FakeOs, ManualClock};
use barge_containers::leases::{
    acquire_container_lease, find_lease, hold_existing_lease, record_lease, recorded_lease,
    resolve_container_class, return_lease_for_project, sweep_all_running_profiles,
    sweep_profile_leases, ContainerClassContext, LeaseAcquireOptions, LeaseAcquireOutcome,
    LeaseError, LeaseRuntime, ObservedContainer, SweepOptions, TeardownOutcome, BARGE_LEASE_LABEL,
};
use barge_containers::transport::{
    LeaseState, LeasedResource, LocalTransport, ProcessTransport, TransportSpec,
};
use serde_json::json;

struct FakeRuntime {
    running: Vec<String>,
    containers: Mutex<BTreeMap<String, Vec<ObservedContainer>>>,
    teardowns: Mutex<Vec<(String, String, bool)>>,
}

impl FakeRuntime {
    fn new(running: &[&str]) -> Self {
        Self {
            running: running.iter().map(|name| (*name).to_owned()).collect(),
            containers: Mutex::new(BTreeMap::new()),
            teardowns: Mutex::new(Vec::new()),
        }
    }

    fn set_containers(&self, profile: &str, rows: Vec<ObservedContainer>) {
        if let Ok(mut guard) = self.containers.lock() {
            guard.insert(profile.to_owned(), rows);
        }
    }

    fn teardowns(&self) -> Vec<(String, String, bool)> {
        self.teardowns
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl LeaseRuntime for FakeRuntime {
    fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
        Ok(self.running.clone())
    }

    fn list_containers(&self, profile: &str) -> Result<Vec<ObservedContainer>, LeaseError> {
        let guard = self
            .containers
            .lock()
            .map_err(|_| LeaseError::runtime("containers lock poisoned"))?;
        Ok(guard.get(profile).cloned().unwrap_or_default())
    }

    fn teardown_project(
        &self,
        profile: &str,
        project: &str,
        remove_volumes: bool,
    ) -> Result<TeardownOutcome, LeaseError> {
        let mut guard = self
            .teardowns
            .lock()
            .map_err(|_| LeaseError::runtime("teardowns lock poisoned"))?;
        guard.push((profile.to_owned(), project.to_owned(), remove_volumes));
        Ok(TeardownOutcome::ok(1))
    }
}

#[test]
fn bare_library_lease_acquire_record_sweep_and_return_without_daemon_or_cli() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("barge-state");
    let checkout_a = temp.path().join("checkout-a");
    let checkout_b = temp.path().join("checkout-b");
    let record_dir = checkout_a.join(".runtime/barge-lease");
    fs::create_dir_all(&checkout_a).expect("mkdir a");
    fs::create_dir_all(&checkout_b).expect("mkdir b");

    let barge = Barge::open_with(
        &state_dir,
        Arc::new(FakeOs::new()),
        Arc::new(ManualClock::new(1_700_000_000_000)),
    )
    .expect("open bare Barge account");
    fs::write(
        state_dir.join("container-profiles.json"),
        json!({ "profiles": [{ "name": "workers", "max": 1 }] }).to_string(),
    )
    .expect("write profiles");

    let runtime = FakeRuntime::new(&["workers"]);
    let class = resolve_container_class(ContainerClassContext::new().ci(true));
    assert_eq!(class, ContainerClass::Worker);

    let owner_a = ContainerOwner::Checkout(fs::canonicalize(&checkout_a).expect("canonical a"));
    let req_a = ContainerLeaseRequest {
        profile: "workers".to_owned(),
        project: "stack-a".to_owned(),
        owner: owner_a.clone(),
        class,
        hold: true,
        wait: None,
    };
    let opts = LeaseAcquireOptions::new(Duration::from_millis(50), Duration::from_millis(10));

    // 1. Acquire lease A and record its ID for `barge.lease` labelling.
    let acquired =
        acquire_container_lease(Some(&barge), &runtime, &req_a, &opts).expect("acquire A");
    let resource = LeasedResource::from_acquisition(LocalTransport::new(), acquired);
    assert_eq!(resource.lease_state(), LeaseState::Held);
    let probe = TransportSpec::new(
        vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
        Duration::from_secs(5),
        "probe lease",
    );
    assert!(resource
        .transport()
        .output(&probe)
        .expect("run probe")
        .status
        .success());
    let lease_a = resource.lease().expect("held lease");
    assert_eq!(BARGE_LEASE_LABEL, "barge.lease");
    record_lease(&record_dir, "workers", "stack-a", Some(lease_a.id())).expect("record lease A");
    assert_eq!(
        recorded_lease(&record_dir, "workers", "stack-a").as_deref(),
        Some(lease_a.id())
    );

    // 2. While A is held, B hits capacity and receives a structured Full error naming A.
    let owner_b = ContainerOwner::Checkout(fs::canonicalize(&checkout_b).expect("canonical b"));
    let req_b = ContainerLeaseRequest {
        profile: "workers".to_owned(),
        project: "stack-b".to_owned(),
        owner: owner_b,
        class,
        hold: false,
        wait: None,
    };
    let err =
        acquire_container_lease(Some(&barge), &runtime, &req_b, &opts).expect_err("pool full");
    let LeaseError::Full(full) = err else {
        panic!("expected LeaseError::Full, got {err:?}");
    };
    assert_eq!(full.profile, "workers");
    assert_eq!(full.active, 1);
    assert_eq!(full.max, 1);
    assert_eq!(full.holders.len(), 1);
    assert_eq!(full.holders[0].project, "stack-a");

    // 3. Drop A's hold; owner A can re-hold it without tearing down the stack.
    drop(resource);
    let renewed_a = hold_existing_lease(&barge, "workers", "stack-a", &owner_a)
        .expect("renew A")
        .expect("renewed lease A");
    assert_eq!(
        find_lease(&barge, "workers", "stack-a")
            .expect("find")
            .expect("present")
            .id,
        renewed_a.id()
    );

    // 4. Drop A again and let B's acquisition sweep and reclaim A's slot.
    drop(renewed_a);
    let LeaseAcquireOutcome::Leased(lease_b) =
        acquire_container_lease(Some(&barge), &runtime, &req_b, &opts).expect("acquire B")
    else {
        panic!("expected leased B");
    };
    assert_eq!(lease_b.project(), "stack-b");
    assert_eq!(
        runtime.teardowns(),
        vec![("workers".to_owned(), "stack-a".to_owned(), false)]
    );

    // 5. Foreign-lease safety + orphan sweep: stack-b is live so its stale container is skipped,
    // while an unreferenced orphan with a deleted checkout is torn down with volumes removed.
    let gone_checkout = temp.path().join("gone-checkout");
    runtime.set_containers(
        "workers",
        vec![
            ObservedContainer::new("stack-b-stale-1")
                .with_project("stack-b")
                .with_barge_lease("old-stale-id")
                .with_owner_path(&checkout_b),
            ObservedContainer::new("orphan-app-1")
                .with_project("orphan-stack")
                .with_barge_lease("missing-lease-id")
                .with_owner_path(&gone_checkout),
        ],
    );
    let sweep = sweep_profile_leases(Some(&barge), &runtime, "workers", &SweepOptions::new())
        .expect("sweep");
    assert!(sweep.ok());
    assert_eq!(sweep.skipped_orphans.len(), 1);
    assert_eq!(sweep.skipped_orphans[0].held_by_lease_id, lease_b.id());
    assert_eq!(sweep.orphans_torn_down.len(), 1);
    assert_eq!(sweep.orphans_torn_down[0].project, "orphan-stack");
    assert!(sweep.orphans_torn_down[0].remove_volumes);
    assert!(
        state_dir
            .join("container-sweep-locks/workers.lock")
            .exists(),
        "default sweep lock uses Barge-owned directory"
    );

    // 6. Delete checkout_b and sweep globally -> OwnerEnded removes volumes and returns lease_b.
    drop(lease_b);
    fs::remove_dir_all(&checkout_b).expect("remove checkout_b");
    runtime.set_containers("workers", Vec::new());
    let final_sweep = sweep_all_running_profiles(Some(&barge), &runtime, &SweepOptions::new())
        .expect("global sweep");
    assert!(final_sweep.ok());
    assert_eq!(final_sweep.returned_leases.len(), 1);
    assert_eq!(
        final_sweep.returned_leases[0].reason,
        ContainerEndReason::OwnerEnded
    );
    assert!(final_sweep.returned_leases[0].remove_volumes);

    // 7. Cleanup record and verify idempotent return.
    record_lease(&record_dir, "workers", "stack-a", None).expect("clear record");
    assert_eq!(recorded_lease(&record_dir, "workers", "stack-a"), None);
    assert!(!return_lease_for_project(Some(&barge), "workers", "stack-b").expect("already gone"));
}
