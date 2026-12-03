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
        rows.push(self.container("running"));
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
        for row in &mut *self.rows.borrow_mut() {
            if row.id == resource.id {
                row.status = Some("exited".into());
            }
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
    assert_eq!(
        EngineRecord::decode(engine.as_bytes(), schema)
            .unwrap()
            .idle_reap_after_epoch_ms,
        None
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
