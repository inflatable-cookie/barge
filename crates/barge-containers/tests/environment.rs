use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use barge_containers::environment::{
    ApplyMode, BackendTarget, BringUp, Desired, EngineRecord, Environment, EnvironmentBackend,
    EnvironmentState, Error, KeepReason, Label, LabelNamespace, Lifecycle, RecordStore, Resource,
    ResourceKind, Retention, Scope, ScopeId, Status, VolumePolicy,
};
use barge_containers::parse::{COMPOSE_PROJECT_LABEL, COMPOSE_SERVICE_LABEL};
use barge_containers::{BackendId, Error as EngineError};

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const TOKEN: &str = "0123456789abcdefABCDEF0123456789";

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

struct Fixture {
    _directory: tempfile::TempDir,
    scope: Scope,
    labels: LabelNamespace,
    store: RecordStore,
    backend: FakeBackend,
    desired: Desired,
}

impl Fixture {
    fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let labels = LabelNamespace::new(prefix)?;
        let scope = Scope::new(
            "app-wt-0123456789ab",
            directory.path(),
            Some(ScopeId::parse(TOKEN)?),
        )?;
        let store = RecordStore::new(directory.path().join("caller-state"));
        let mut ownership = scope.labels(&labels);
        ownership.insert(COMPOSE_PROJECT_LABEL.to_owned(), scope.project().to_owned());
        let backend = FakeBackend {
            target: BackendTarget::new(
                &BackendId::colima_nerdctl(),
                "fixture-profile",
                "driver-default",
            )?,
            ownership,
            rows: RefCell::default(),
            events: RefCell::default(),
            failed_remove: Cell::default(),
            failed_stop: Cell::default(),
            new_workload_on_stop: Cell::default(),
            applied_image: Cell::default(),
            failed_apply: Cell::default(),
            failed_observe: Cell::default(),
            partial_apply: Cell::default(),
        };
        Ok(Self {
            _directory: directory,
            scope,
            labels,
            store,
            backend,
            desired: Desired::new("render-digest", &["web"])?,
        })
    }

    fn environment(&self) -> Result<Environment<'_>, Error> {
        Environment::new(&self.scope, &self.labels, &self.store, &self.backend)
    }

    fn ensure(&self, retention: Retention) -> Result<BringUp, Error> {
        self.environment()?
            .ensure(&self.desired, retention, ApplyMode::Preserve, deadline())
    }

    fn status(&self) -> Result<Status, Error> {
        Ok(self
            .environment()?
            .reconcile(Some(&self.desired), deadline())?
            .status)
    }

    fn holds_path(&self) -> std::path::PathBuf {
        self.store
            .directory()
            .join(format!("{}.holds.lock", self.scope.project()))
    }

    fn resource(&self, kind: ResourceKind, name: &str) -> Resource {
        Resource::new(
            kind,
            name.to_owned(),
            name.to_owned(),
            self.backend.ownership.clone(),
            None,
        )
    }
}

struct FakeBackend {
    target: BackendTarget,
    ownership: BTreeMap<String, String>,
    rows: RefCell<Vec<Resource>>,
    events: RefCell<Vec<String>>,
    failed_remove: Cell<bool>,
    failed_stop: Cell<bool>,
    new_workload_on_stop: Cell<bool>,
    applied_image: Cell<Option<&'static str>>,
    failed_apply: Cell<bool>,
    failed_observe: Cell<bool>,
    partial_apply: Cell<bool>,
}

impl FakeBackend {
    fn container(&self, status: &str) -> Resource {
        let mut labels = self.ownership.clone();
        labels.insert(COMPOSE_SERVICE_LABEL.to_owned(), "web".to_owned());
        Resource::new(
            ResourceKind::Container,
            ID.to_owned(),
            "web-1".to_owned(),
            labels,
            Some(status.into()),
        )
    }
}

impl EnvironmentBackend for FakeBackend {
    fn target(&self) -> &BackendTarget {
        &self.target
    }

    fn inventory(&self, project: &str, _deadline: Instant) -> Result<Vec<Resource>, EngineError> {
        assert_eq!(self.ownership[COMPOSE_PROJECT_LABEL], project);
        if self.failed_observe.get() {
            return Err(EngineError::InvalidOutput("inventory unavailable"));
        }
        Ok(self.rows.borrow().clone())
    }

    fn apply(
        &self,
        _project: &str,
        _mode: ApplyMode,
        _deadline: Instant,
    ) -> Result<(), EngineError> {
        self.events.borrow_mut().push("apply".to_owned());
        if self.failed_apply.get() {
            return Err(EngineError::InvalidOutput("apply failed before the effect"));
        }
        let mut rows = self.rows.borrow_mut();
        rows.retain(|row| row.kind != ResourceKind::Container);
        let mut applied = self.container("running");
        applied.image = self.applied_image.get().map(str::to_owned);
        rows.push(applied);
        if self.partial_apply.get() {
            return Err(EngineError::InvalidOutput(
                "apply failed after creating a container",
            ));
        }
        Ok(())
    }

    fn stop(&self, resource: &Resource, _deadline: Instant) -> Result<(), EngineError> {
        self.events
            .borrow_mut()
            .push(format!("stop {}", resource.name));
        if self.failed_stop.get() {
            return Err(EngineError::InvalidOutput("engine rejected the stop"));
        }
        let mut rows = self.rows.borrow_mut();
        for row in &mut *rows {
            if row.id == resource.id {
                row.status = Some("exited".into());
            }
        }
        if self.new_workload_on_stop.replace(false) {
            let mut newcomer = self.container("running");
            newcomer.id = NEW_ID.to_owned();
            newcomer.name = "web-2".to_owned();
            rows.push(newcomer);
        }
        Ok(())
    }

    fn remove(&self, resource: &Resource, _deadline: Instant) -> Result<(), EngineError> {
        self.events
            .borrow_mut()
            .push(format!("remove {}", resource.name));
        if self.failed_remove.get() && resource.kind == ResourceKind::Volume {
            return Err(EngineError::InvalidOutput("volume is in use"));
        }
        self.rows.borrow_mut().retain(|row| row.id != resource.id);
        Ok(())
    }
}

#[test]
fn bare_library_creates_reuses_holds_reaps_resumes_and_retires() {
    let fixture = Fixture::new("org.example").unwrap();
    let env = fixture.environment().unwrap();

    assert_eq!(fixture.status().unwrap(), Status::Missing);
    assert!(
        !fixture.store.directory().exists(),
        "a pure read created state"
    );
    let (up, mut first) = env
        .ensure_held(
            &fixture.desired,
            Retention::Held,
            ApplyMode::Preserve,
            deadline(),
        )
        .unwrap();
    let BringUp::Applied {
        created, attached, ..
    } = up
    else {
        panic!("first ensure did not apply the new render");
    };
    assert_eq!(created, [ID]);
    assert!(attached.is_empty());
    assert_eq!(fixture.ensure(Retention::Held).unwrap(), BringUp::Reused);
    let mut last = env.hold().unwrap();
    assert!(
        env.reconcile(Some(&fixture.desired), deadline())
            .unwrap()
            .busy
    );
    assert_eq!(fixture.status().unwrap(), Status::Healthy);
    let changed = Desired::new("other-render", &["web"]).unwrap();
    assert!(matches!(
        env.ensure(&changed, Retention::Held, ApplyMode::Recreate, deadline()),
        Err(Error::Busy)
    ));
    assert_eq!(
        env.stop(deadline()).unwrap().blocked,
        Some(KeepReason::Held)
    );
    assert_eq!(
        env.retire(VolumePolicy::RemoveEphemeral, deadline())
            .unwrap()
            .blocked,
        Some(KeepReason::Held)
    );
    env.release(&mut first, 10).unwrap();
    assert_eq!(
        env.gc(20, deadline()).unwrap().blocked,
        Some(KeepReason::Held)
    );
    env.release(&mut last, 30).unwrap();
    assert_eq!(
        env.gc(29, deadline()).unwrap().blocked,
        Some(KeepReason::NotDue)
    );

    let mut new_hold = env.hold().unwrap();
    assert_eq!(
        env.gc(30, deadline()).unwrap().blocked,
        Some(KeepReason::Held)
    );
    env.release(&mut new_hold, 40).unwrap();
    assert_eq!(
        env.gc(30, deadline()).unwrap().blocked,
        Some(KeepReason::NotDue)
    );
    let reaped = env.gc(40, deadline()).unwrap();
    assert_eq!(reaped.stopped.len(), 1);
    assert!(reaped.removed.is_empty());
    assert_eq!(fixture.status().unwrap(), Status::Stale);
    assert!(env.hold().is_err(), "stopped environment was attachable");

    let BringUp::Applied {
        created, attached, ..
    } = fixture.ensure(Retention::Held).unwrap()
    else {
        panic!("stopped workload did not resume");
    };
    assert!(created.is_empty());
    assert_eq!(attached, [ID]);
    assert_eq!(
        env.retire(VolumePolicy::Keep, deadline())
            .unwrap()
            .removed
            .len(),
        1
    );
    assert!(env
        .retire(VolumePolicy::Keep, deadline())
        .unwrap()
        .idempotent());
    assert_eq!(
        fixture.backend.events.borrow().as_slice(),
        ["apply", "stop web-1", "apply", "remove web-1"]
    );
}

#[test]
fn adopts_a_legacy_record_and_labelled_stack_in_place_while_held() {
    let mut fixture = Fixture::new("com.effigy").unwrap();
    let schema = "effigy.environment.v1";
    fixture.store = fixture.store.with_prior_schema(schema);
    std::fs::create_dir(fixture.store.directory()).unwrap();
    let engine = format!(
        r#"{{"schema":"{schema}","retention":"held","project":"{}"}}"#,
        fixture.scope.project()
    );
    let bytes = format!(
        r#"{{"generation":7,"state":"active","desired":"render-digest","backend":{{"engine":"colima-nerdctl","context":"fixture-profile","source":"driver-default"}},"engine":{engine}}}"#
    );
    let path = fixture.store.record_path(&fixture.scope).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    fixture
        .backend
        .rows
        .borrow_mut()
        .push(fixture.backend.container("running"));
    let prefix_only = BTreeMap::from([(
        COMPOSE_PROJECT_LABEL.to_owned(),
        fixture.scope.project().to_owned(),
    )]);
    let volume = format!("{}-cache-data", fixture.scope.project());
    fixture.backend.rows.borrow_mut().push(Resource::new(
        ResourceKind::Volume,
        volume.clone(),
        volume,
        prefix_only,
        None,
    ));

    let env = fixture.environment().unwrap();
    let mut legacy_gate = fixture.store.try_lock(&fixture.scope).unwrap().unwrap();
    let hold = legacy_gate.hold().unwrap();
    drop(legacy_gate);
    assert_eq!(fixture.status().unwrap(), Status::Healthy);
    assert_eq!(fixture.ensure(Retention::Held).unwrap(), BringUp::Reused);
    assert_eq!(
        env.gc(u64::MAX, deadline()).unwrap().blocked,
        Some(KeepReason::Held)
    );
    assert_eq!(
        env.retire(VolumePolicy::RemoveEphemeral, deadline())
            .unwrap()
            .blocked,
        Some(KeepReason::Held)
    );
    drop(hold);
    assert_eq!(
        env.gc(u64::MAX, deadline()).unwrap().blocked,
        Some(KeepReason::NotDue)
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), bytes);
    assert!(fixture.backend.events.borrow().is_empty());
}

#[test]
fn an_owned_recordless_live_stack_is_adopted_as_persistent() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture
        .backend
        .rows
        .borrow_mut()
        .push(fixture.backend.container("running"));
    assert_eq!(fixture.status().unwrap(), Status::Orphaned);
    assert_eq!(fixture.ensure(Retention::Held).unwrap(), BringUp::Adopted);
    let env = fixture.environment().unwrap();
    let view = env.reconcile(Some(&fixture.desired), deadline()).unwrap();
    assert_eq!(view.status, Status::Healthy);
    let adopted = view.record.unwrap();
    assert_eq!(adopted.engine.retention, Retention::Persistent);
    assert_eq!(adopted.desired, None);
    assert_eq!(
        env.gc(u64::MAX, deadline()).unwrap().blocked,
        Some(KeepReason::Persistent)
    );
    assert!(fixture.backend.events.borrow().is_empty());
}

#[test]
fn a_foreign_scope_or_lease_protects_the_entire_project() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    let mut foreign = fixture.backend.container("running");
    foreign.id = "other-id".to_owned();
    foreign.labels.insert(
        fixture.labels.key(Label::Lease),
        "someone-elses-lease".to_owned(),
    );
    fixture.backend.rows.borrow_mut().push(foreign.clone());
    assert_eq!(fixture.status().unwrap(), Status::ForeignHeld);
    let env = fixture.environment().unwrap();
    assert!(env
        .ensure(
            &fixture.desired,
            Retention::Held,
            ApplyMode::Recreate,
            deadline()
        )
        .is_err());
    let retired = env
        .retire(VolumePolicy::RemoveEphemeral, deadline())
        .unwrap();
    assert_eq!(retired.blocked, Some(KeepReason::Foreign));
    assert!(!retired.ok());
    assert_eq!(retired.kept.len(), 2);
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);

    let moved = Scope::new(
        fixture.scope.project(),
        fixture.scope.checkout(),
        Some(ScopeId::parse("ffffffffffffffffffffffffffffffff").unwrap()),
    )
    .unwrap();
    let other =
        Environment::new(&moved, &fixture.labels, &fixture.store, &fixture.backend).unwrap();
    assert!(other.hold().is_err());
}

#[test]
fn retirement_preserves_data_and_reports_and_retries_a_failed_deletion() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    let mut data = fixture.resource(ResourceKind::Volume, "data");
    data.labels
        .insert(fixture.labels.key(Label::Persist), "TRUE".to_owned());
    let cache = fixture.resource(ResourceKind::Volume, "cache");
    let net = fixture.resource(ResourceKind::Network, "default-net");
    fixture.backend.rows.borrow_mut().extend([
        data.clone(),
        cache.clone(),
        net.clone(),
        net.clone(),
    ]);
    fixture.backend.failed_remove.set(true);
    let env = fixture.environment().unwrap();

    let first = env
        .retire(VolumePolicy::RemoveEphemeral, deadline())
        .unwrap();
    assert!(!first.ok());
    assert!(!first.idempotent());
    assert_eq!(first.remaining().len(), 1);
    assert_eq!(first.remaining()[0].resource, cache);
    assert!(first.remaining()[0].error.contains("volume is in use"));
    assert_eq!(
        first
            .removed
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["web-1", "default-net"]
    );
    assert_eq!(first.kept[0].reason, KeepReason::PersistentVolume);
    assert_eq!(fixture.status().unwrap(), Status::Drifted);

    fixture.backend.failed_remove.set(false);
    let second = env
        .retire(VolumePolicy::RemoveEphemeral, deadline())
        .unwrap();
    assert!(second.ok());
    assert_eq!(second.removed, [cache]);
    assert_eq!(fixture.backend.rows.borrow().as_slice(), &[data]);
    assert!(env
        .retire(VolumePolicy::RemoveEphemeral, deadline())
        .unwrap()
        .idempotent());
}

#[test]
fn unknown_record_or_inventory_does_not_grant_teardown_authority() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    fixture.backend.failed_observe.set(true);
    let env = fixture.environment().unwrap();
    assert!(matches!(
        env.retire(VolumePolicy::Keep, deadline()),
        Err(Error::Backend(_))
    ));
    fixture.backend.failed_observe.set(false);
    let path = fixture.store.record_path(&fixture.scope).unwrap();
    std::fs::write(&path, br#"{"bad":true}"#).unwrap();
    assert!(matches!(env.stop(deadline()), Err(Error::State { .. })));
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);
}

#[test]
fn failed_apply_leaves_pending_and_does_not_claim_a_new_render() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    let changed = Desired::new("unapplied-render", &["web"]).unwrap();
    let env = fixture.environment().unwrap();
    fixture.backend.failed_apply.set(true);
    assert!(env
        .ensure(&changed, Retention::Held, ApplyMode::Recreate, deadline())
        .is_err());
    let pending = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert_eq!(pending.state, Lifecycle::Pending);
    assert_eq!(pending.desired.as_deref(), Some("render-digest"));
    assert!(env.hold().is_err());
    fixture.backend.failed_apply.set(false);
    assert!(matches!(
        env.ensure(&changed, Retention::Held, ApplyMode::Recreate, deadline())
            .unwrap(),
        BringUp::Applied { .. }
    ));
}

#[test]
fn interrupted_initial_creation_reapplies_without_recreating_existing_ids() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.backend.partial_apply.set(true);
    let env = fixture.environment().unwrap();
    assert!(env
        .ensure(
            &fixture.desired,
            Retention::Held,
            ApplyMode::Preserve,
            deadline()
        )
        .is_err());
    assert_eq!(fixture.status().unwrap(), Status::Drifted);
    fixture.backend.partial_apply.set(false);
    let BringUp::Applied {
        created, attached, ..
    } = fixture.ensure(Retention::Held).unwrap()
    else {
        panic!("pending create did not verify the existing workload");
    };
    assert!(created.is_empty());
    assert_eq!(attached, [ID]);
}

#[test]
fn transition_admission_excludes_new_holds() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    let gate = fixture.store.try_lock(&fixture.scope).unwrap().unwrap();
    assert!(matches!(
        fixture.environment().unwrap().hold(),
        Err(Error::Busy)
    ));
    assert_eq!(
        fixture
            .environment()
            .unwrap()
            .gc(0, deadline())
            .unwrap()
            .blocked,
        Some(KeepReason::Held)
    );
    drop(gate);
    assert!(fixture.environment().unwrap().hold().is_ok());
}

#[test]
fn shared_hold_contention_is_busy_and_can_be_retried() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    let env = fixture.environment().unwrap();
    drop(env.hold().unwrap());

    let probe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.holds_path())
        .unwrap();
    probe.try_lock().unwrap();
    assert!(matches!(env.hold(), Err(Error::Busy)));
    assert!(matches!(
        env.ensure_held(
            &fixture.desired,
            Retention::Persistent,
            ApplyMode::Preserve,
            deadline()
        ),
        Err(Error::Busy)
    ));
    probe.unlock().unwrap();
    assert!(env.hold().is_ok());
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);
}

#[test]
fn preserve_refuses_render_drift_on_a_live_stack() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    let env = fixture.environment().unwrap();
    let changed = Desired::new("other-render", &["web"]).unwrap();
    let before = fixture.store.read(&fixture.scope).unwrap();
    assert_eq!(
        env.reconcile(Some(&changed), deadline()).unwrap().status,
        Status::Drifted
    );
    assert!(matches!(
        env.ensure(&changed, Retention::Held, ApplyMode::Preserve, deadline()),
        Err(Error::Refused(
            "existing environment has a different render"
        ))
    ));
    assert_eq!(fixture.store.read(&fixture.scope).unwrap(), before);
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);
}

#[test]
fn preserve_refuses_a_live_orphan_with_different_services() {
    let fixture = Fixture::new("org.example").unwrap();
    let mut worker = fixture.backend.container("running");
    worker
        .labels
        .insert(COMPOSE_SERVICE_LABEL.to_owned(), "worker".to_owned());
    fixture.backend.rows.borrow_mut().push(worker);
    assert_eq!(fixture.status().unwrap(), Status::Orphaned);
    assert!(matches!(
        fixture.ensure(Retention::Held),
        Err(Error::Refused(
            "unrecorded live environment has a different service set"
        ))
    ));
    assert_eq!(fixture.store.read(&fixture.scope).unwrap(), None);
    assert!(fixture.backend.events.borrow().is_empty());
}

#[test]
fn apply_refuses_to_attach_when_an_existing_id_changes_image() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.backend.applied_image.set(Some("original-image"));
    fixture.ensure(Retention::Held).unwrap();
    let env = fixture.environment().unwrap();
    let changed = Desired::new("other-render", &["web"]).unwrap();
    fixture.backend.applied_image.set(Some("changed-image"));

    assert!(matches!(
        env.ensure(&changed, Retention::Held, ApplyMode::Recreate, deadline()),
        Err(Error::Refused(
            "attached workload changed identity during apply"
        ))
    ));
    let pending = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert_eq!(pending.state, Lifecycle::Pending);
    assert_eq!(pending.desired.as_deref(), Some("render-digest"));
    assert!(env.hold().is_err());
}

#[test]
fn unhealthy_and_starting_workloads_are_drifted() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    let env = fixture.environment().unwrap();
    for (status, expected) in [
        ("running (health: starting)", Status::Drifted),
        ("running (unhealthy)", Status::Drifted),
        ("running (healthy)", Status::Healthy),
    ] {
        fixture.backend.rows.borrow_mut()[0].status = Some(status.into());
        assert_eq!(
            env.reconcile(Some(&fixture.desired), deadline())
                .unwrap()
                .status,
            expected,
            "{status}"
        );
        assert_eq!(
            env.reconcile(None, deadline()).unwrap().status,
            expected,
            "{status} without a requested render"
        );
    }
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);
}

#[test]
fn stop_reports_a_new_live_workload_and_keeps_the_record_pending() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    fixture.backend.new_workload_on_stop.set(true);
    let env = fixture.environment().unwrap();
    let stopped = env.stop(deadline()).unwrap();

    assert!(!stopped.ok());
    assert_eq!(stopped.stopped.len(), 1);
    assert_eq!(stopped.stopped[0].id, ID);
    assert_eq!(stopped.remaining().len(), 1);
    assert_eq!(stopped.remaining()[0].resource.id, NEW_ID);
    assert!(stopped.remaining()[0].error.contains("new live workload"));
    assert_eq!(fixture.status().unwrap(), Status::Drifted);
    assert_eq!(
        fixture.backend.events.borrow().as_slice(),
        ["apply", "stop web-1"]
    );
    assert_eq!(env.stop(deadline()).unwrap().stopped[0].id, NEW_ID);
    assert_eq!(fixture.status().unwrap(), Status::Stale);
}

#[test]
fn failed_stop_retains_the_backend_cause_and_allows_retry() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    fixture.backend.failed_stop.set(true);
    let env = fixture.environment().unwrap();
    let failed = env.stop(deadline()).unwrap();

    assert!(!failed.ok());
    assert!(failed.stopped.is_empty());
    assert_eq!(failed.remaining().len(), 1);
    assert!(failed.remaining()[0]
        .error
        .contains("engine rejected the stop"));
    assert_eq!(fixture.status().unwrap(), Status::Drifted);
    fixture.backend.failed_stop.set(false);
    assert_eq!(env.stop(deadline()).unwrap().stopped.len(), 1);
    assert_eq!(fixture.status().unwrap(), Status::Stale);
}

#[test]
fn legacy_v1_engine_record_without_a_timer_round_trips() {
    let old = serde_json::json!({
        "schema": "effigy.environment.v1",
        "retention": "held",
        "project": "legacy"
    });
    let bytes = serde_json::to_vec(&old).unwrap();
    let decoded = EngineRecord::decode(&bytes, "effigy.environment.v1").unwrap();

    assert_eq!(
        decoded,
        EngineRecord::new("effigy.environment.v1", Retention::Held, "legacy")
    );
    assert_eq!(serde_json::to_value(decoded).unwrap(), old);
    assert!(EngineRecord::decode(&bytes, "other.schema").is_err());
}

#[test]
fn gc_reaps_only_the_current_due_timer_and_retention_can_be_promoted() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    let env = fixture.environment().unwrap();
    let active = fixture.store.read(&fixture.scope).unwrap().unwrap();

    let mut first = env.hold().unwrap();
    let activity = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert!(activity.engine.idle_reap_activity.is_some());
    assert_eq!(activity.engine.idle_reap_after_epoch_ms, None);
    env.release(&mut first, 100).unwrap();
    let armed = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert_eq!(armed.generation, active.generation);
    assert_eq!(armed.state, Lifecycle::Active);
    assert_eq!(armed.engine.idle_reap_after_epoch_ms, Some(100));
    assert_eq!(
        env.gc(99, deadline()).unwrap().blocked,
        Some(KeepReason::NotDue)
    );

    let mut second = env.hold().unwrap();
    let reattached = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert_ne!(
        reattached.engine.idle_reap_activity,
        activity.engine.idle_reap_activity
    );
    assert_eq!(reattached.engine.idle_reap_after_epoch_ms, None);
    assert_eq!(
        env.gc(100, deadline()).unwrap().blocked,
        Some(KeepReason::Held)
    );
    env.release(&mut second, 200).unwrap();
    assert_eq!(
        env.gc(100, deadline()).unwrap().blocked,
        Some(KeepReason::NotDue)
    );
    assert_eq!(env.gc(200, deadline()).unwrap().stopped.len(), 1);
    let stopped = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert_eq!(stopped.state, Lifecycle::Stopped);
    assert_eq!(stopped.engine.idle_reap_after_epoch_ms, None);
    assert_eq!(stopped.engine.idle_reap_token, None);

    fixture.ensure(Retention::Held).unwrap();
    let mut third = env.hold().unwrap();
    env.release(&mut third, 300).unwrap();
    assert_eq!(
        fixture.ensure(Retention::Persistent).unwrap(),
        BringUp::Reused
    );
    assert_eq!(fixture.ensure(Retention::Held).unwrap(), BringUp::Reused);
    assert_eq!(
        env.gc(300, deadline()).unwrap().blocked,
        Some(KeepReason::Persistent)
    );
    let persistent = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert_eq!(persistent.engine.retention, Retention::Persistent);
    assert_eq!(persistent.engine.idle_reap_after_epoch_ms, None);
    assert_eq!(
        fixture.backend.events.borrow().as_slice(),
        ["apply", "stop web-1", "apply"]
    );
}

#[test]
fn unverifiable_holds_block_mutating_operations() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    // A directory in place of a hold file makes the holder observation fail.
    std::fs::create_dir(fixture.holds_path()).unwrap();
    let env = fixture.environment().unwrap();
    let changed = Desired::new("other-render", &["web"]).unwrap();
    assert!(matches!(
        env.ensure(&changed, Retention::Held, ApplyMode::Recreate, deadline()),
        Err(Error::State { .. })
    ));
    assert!(matches!(env.stop(deadline()), Err(Error::State { .. })));
    assert!(matches!(
        env.retire(VolumePolicy::Keep, deadline()),
        Err(Error::State { .. })
    ));
    assert!(matches!(
        env.gc(u64::MAX, deadline()),
        Err(Error::State { .. })
    ));
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);
}

#[test]
fn inactive_hold_leaves_record_and_hold_state_unchanged() {
    let fixture = Fixture::new("org.example").unwrap();
    let env = fixture.environment().unwrap();
    assert!(matches!(
        env.hold(),
        Err(Error::Refused("environment has no active record"))
    ));
    assert_eq!(fixture.store.read(&fixture.scope).unwrap(), None);
    assert!(!fixture.holds_path().exists());

    fixture.ensure(Retention::Held).unwrap();
    env.stop(deadline()).unwrap();
    let stopped = fixture.store.read(&fixture.scope).unwrap().unwrap();
    assert!(matches!(
        env.hold(),
        Err(Error::Refused("environment record is inactive or foreign"))
    ));
    assert_eq!(fixture.store.read(&fixture.scope).unwrap(), Some(stopped));
    assert!(!fixture.holds_path().exists());

    fixture.ensure(Retention::Held).unwrap();
    fixture.backend.rows.borrow_mut().clear();
    assert_eq!(fixture.status().unwrap(), Status::Stale);
    let (up, _hold) = env
        .ensure_held(
            &fixture.desired,
            Retention::Held,
            ApplyMode::Preserve,
            deadline(),
        )
        .unwrap();
    assert!(matches!(up, BringUp::Applied { .. }));
    assert_eq!(
        env.stop(deadline()).unwrap().blocked,
        Some(KeepReason::Held)
    );
}

#[test]
fn recorded_backend_keeps_its_source_and_an_unknown_engine_refuses_stop() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Persistent).unwrap();
    let mut gate = fixture.store.try_lock(&fixture.scope).unwrap().unwrap();
    let mut record = gate.read().unwrap().unwrap();
    assert_eq!(record.backend.engine, fixture.backend.target.engine);
    assert_eq!(record.backend.context, "fixture-profile");
    assert_eq!(record.backend.source, "driver-default");
    record.backend.engine = "unknown-engine".to_owned();
    gate.write(&record).unwrap();
    drop(gate);

    assert_eq!(fixture.status().unwrap(), Status::ForeignHeld);
    let refused = fixture.environment().unwrap().stop(deadline()).unwrap();
    assert_eq!(refused.blocked, Some(KeepReason::Foreign));
    assert_eq!(fixture.backend.events.borrow().as_slice(), ["apply"]);
}

#[test]
fn caller_state_directories_isolate_admission_and_holders() {
    let fixture = Fixture::new("org.example").unwrap();
    fixture.ensure(Retention::Held).unwrap();
    let env = fixture.environment().unwrap();
    let _hold = env.hold().unwrap();
    let other = RecordStore::new(
        fixture
            .store
            .directory()
            .with_file_name("other-checkout-state"),
    );

    assert!(fixture.store.busy(&fixture.scope).unwrap());
    assert!(!other.busy(&fixture.scope).unwrap());
    assert_eq!(other.read(&fixture.scope).unwrap(), None);
    assert!(!other.directory().exists());
}

#[test]
fn admitted_callback_runs_under_gate_and_failure_does_not_activate() {
    let fixture = Fixture::new("org.example").unwrap();
    let env = fixture.environment().unwrap();
    let failed = env.ensure_with(
        &fixture.desired,
        Retention::Held,
        ApplyMode::Preserve,
        deadline(),
        |_, record, _| {
            assert_eq!(record.state, Lifecycle::Active);
            assert!(fixture.store.try_lock(&fixture.scope).unwrap().is_none());
            Err::<(), _>(std::io::Error::other("publication failed"))
        },
    );
    assert!(failed.is_err());
    assert_eq!(
        fixture.store.read(&fixture.scope).unwrap().unwrap().state,
        Lifecycle::Pending
    );
    let (_, result) = env
        .ensure_with(
            &fixture.desired,
            Retention::Held,
            ApplyMode::Preserve,
            deadline(),
            |_, _, _| {
                assert!(fixture.store.try_lock(&fixture.scope).unwrap().is_none());
                Ok(42)
            },
        )
        .unwrap();
    assert_eq!(result, 42);
    assert_eq!(
        fixture.store.read(&fixture.scope).unwrap().unwrap().state,
        Lifecycle::Active
    );
}

#[test]
fn idle_tokens_fence_old_timers() {
    let fixture = Fixture::new("org.example").unwrap();
    let env = fixture.environment().unwrap();
    let (_, mut first) = env
        .ensure_held(
            &fixture.desired,
            Retention::Held,
            ApplyMode::Preserve,
            deadline(),
        )
        .unwrap();
    let first_token = env.release_and_arm(&mut first, 10).unwrap().unwrap();
    let mut second = env.hold().unwrap();
    let second_token = env.release_and_arm(&mut second, 10).unwrap().unwrap();
    assert_ne!(first_token, second_token);
    assert_eq!(
        env.gc_with_token(10, Some(&first_token), deadline())
            .unwrap()
            .blocked,
        Some(KeepReason::StaleIdleToken)
    );
    assert_eq!(
        env.gc_with_token(10, Some(&second_token), deadline())
            .unwrap()
            .stopped
            .len(),
        1
    );
}

#[derive(Debug)]
struct NamedStore {
    inner: RecordStore,
    holders:
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<()>>>>,
    attached: std::sync::Mutex<Vec<(String, barge_containers::environment::AttachMode)>>,
}
#[derive(Debug)]
struct NamedGate<'a> {
    inner: Box<dyn barge_containers::environment::StateGuard<'a> + 'a>,
    store: &'a NamedStore,
}
#[derive(Debug)]
struct NamedHold {
    id: String,
    identity: std::sync::Arc<()>,
    holders:
        std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<()>>>>,
}
impl barge_containers::environment::HoldGuard for NamedHold {}
impl Drop for NamedHold {
    fn drop(&mut self) {
        let mut holders = self
            .holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if holders
            .get(&self.id)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, &self.identity))
        {
            holders.remove(&self.id);
        }
    }
}
impl<'a> barge_containers::environment::StateGuard<'a> for NamedGate<'a> {
    fn read(&self) -> std::io::Result<Option<barge_containers::environment::EnvironmentRecord>> {
        self.inner.read()
    }
    fn write(
        &mut self,
        record: &barge_containers::environment::EnvironmentRecord,
    ) -> std::io::Result<()> {
        self.inner.write(record)
    }
    fn held(&self) -> std::io::Result<bool> {
        Ok(!self
            .store
            .holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty())
    }
    fn hold(&mut self) -> std::io::Result<Box<dyn barge_containers::environment::HoldGuard + 'a>> {
        self.inner.hold()
    }
    fn hold_identified(
        &mut self,
        holder: &barge_containers::environment::HolderId,
        mode: barge_containers::environment::AttachMode,
    ) -> std::io::Result<Box<dyn barge_containers::environment::HoldGuard + 'a>> {
        self.store
            .attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((holder.as_str().to_owned(), mode));
        let identity = std::sync::Arc::new(());
        self.store
            .holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(holder.as_str().to_owned(), identity.clone());
        Ok(Box::new(NamedHold {
            id: holder.as_str().to_owned(),
            identity,
            holders: self.store.holders.clone(),
        }))
    }
    fn release_identified(
        &mut self,
        holder: &barge_containers::environment::HolderId,
    ) -> std::io::Result<bool> {
        Ok(self
            .store
            .holders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(holder.as_str())
            .is_some())
    }
}
impl EnvironmentState for NamedStore {
    fn read(
        &self,
        scope: &Scope,
    ) -> std::io::Result<Option<barge_containers::environment::EnvironmentRecord>> {
        self.inner.read(scope)
    }
    fn busy(&self, scope: &Scope) -> std::io::Result<bool> {
        Ok(self.inner.busy(scope)?
            || !self
                .holders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty())
    }
    fn try_lock(
        &self,
        scope: &Scope,
    ) -> std::io::Result<Option<Box<dyn barge_containers::environment::StateGuard<'_> + '_>>> {
        Ok(self.inner.try_lock(scope)?.map(|inner| {
            Box::new(NamedGate { inner, store: self })
                as Box<dyn barge_containers::environment::StateGuard<'_>>
        }))
    }
}

#[test]
fn identified_holders_reach_adapter_and_recovery_release_arms() {
    use barge_containers::environment::{AttachMode, HolderId};
    let fixture = Fixture::new("org.example").unwrap();
    let store = NamedStore {
        inner: fixture.store.clone(),
        holders: Default::default(),
        attached: Default::default(),
    };
    let env = Environment::new(&fixture.scope, &fixture.labels, &store, &fixture.backend).unwrap();
    env.ensure(
        &fixture.desired,
        Retention::Held,
        ApplyMode::Preserve,
        deadline(),
    )
    .unwrap();
    assert!(HolderId::new("").is_err());
    let id = HolderId::new("opaque/run").unwrap();
    let hold = env
        .hold_identified(&id, AttachMode::AttachExisting)
        .unwrap();
    assert_eq!(hold.holder_id(), Some(&id));
    assert_eq!(
        *store.attached.lock().unwrap(),
        [("opaque/run".to_owned(), AttachMode::AttachExisting)]
    );
    let token = env.release_identified(&id, 10).unwrap().unwrap();
    assert_eq!(
        env.gc_with_token(10, Some(&token), deadline())
            .unwrap()
            .stopped
            .len(),
        1
    );
    drop(hold);
}
