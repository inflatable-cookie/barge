//! Cooperative lifecycle for container environments on caller-selected backends and state.

mod backend;
mod hold;
mod ops;
mod reconcile;
mod record;
pub mod record_file;
mod retire;
mod scope;
mod store;

pub use backend::{BackendTarget, ComposeBackend, EnvironmentBackend, Resource, ResourceKind};
pub use hold::Hold;
pub use ops::{ApplyMode, BringUp, Environment, Error};
pub use reconcile::{Desired, Status, View};
pub use record::{EngineRecord, EnvironmentRecord, Lifecycle, Retention};
pub use retire::{FailedResource, KeepReason, KeptResource, RetireOutcome, VolumePolicy};
pub use scope::{named_volume_belongs_to, Label, LabelNamespace, Scope, ScopeId, LEASE_LABEL};
pub use store::{EnvironmentState, HoldGuard, RecordStore, StateGuard};
