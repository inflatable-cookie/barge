//! Environment coordination and gated engine apply.

use std::fmt;
use std::io;
use std::time::Instant;

use super::backend::remaining;
use super::reconcile::{is_live, is_workload, matches_services, running};
use super::record::SCHEMA;
use super::{
    Desired, EngineRecord, EnvironmentBackend, EnvironmentRecord, EnvironmentState, Hold,
    LabelNamespace, Lifecycle, Resource, Retention, Scope, StateGuard,
};

/// A lifecycle operation failed or was refused before it could proceed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Record storage or holder information is unavailable.
    State {
        /// Operation that could not complete.
        operation: &'static str,
        /// Underlying state error.
        source: io::Error,
    },
    /// The engine could not complete or prove the requested operation.
    Backend(crate::Error),
    /// A concurrent transition or holder protects the environment.
    Busy,
    /// Runtime ownership or lifecycle evidence did not permit the operation.
    Refused(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State { operation, source } => write!(f, "{operation}: {source}"),
            Self::Backend(error) => error.fmt(f),
            Self::Busy => f.write_str("environment is held or changing"),
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::State { source, .. } => Some(source),
            Self::Backend(error) => Some(error),
            _ => None,
        }
    }
}

impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        Self::Backend(error)
    }
}

pub(super) fn state_error(operation: &'static str) -> impl FnOnce(io::Error) -> Error {
    move |source| Error::State { operation, source }
}

/// Whether an apply can replace an existing owned workload to address drift.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ApplyMode {
    /// Keep extant workload IDs. Adopt a live stack with no render record.
    #[default]
    Preserve,
    /// Permit applying a new render over an idle, positively owned stack.
    Recreate,
}

/// Result of ensuring a project, with attribution for observed creations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BringUp {
    /// Existing active record and running workload reused.
    Reused,
    /// Existing workloads adopted without touching the backend.
    Adopted,
    /// An apply ran, and observations identify which workload IDs it created.
    Applied {
        /// Full container IDs absent before the successful apply.
        created: Vec<String>,
        /// Full container IDs that were already present.
        attached: Vec<String>,
    },
}

/// Lifecycle operations bound to one scope, state owner, and engine context.
pub struct Environment<'scope> {
    pub(super) scope: &'scope Scope,
    pub(super) labels: &'scope LabelNamespace,
    pub(super) state: &'scope dyn EnvironmentState,
    pub(super) backend: &'scope dyn EnvironmentBackend,
}

impl fmt::Debug for Environment<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment")
            .field("scope", self.scope)
            .field("target", self.backend.target())
            .finish_non_exhaustive()
    }
}

impl<'scope> Environment<'scope> {
    /// Bind the caller-resolved project and its existing state authority.
    pub fn new(
        scope: &'scope Scope,
        labels: &'scope LabelNamespace,
        state: &'scope dyn EnvironmentState,
        backend: &'scope dyn EnvironmentBackend,
    ) -> Result<Self, Error> {
        scope
            .validate()
            .map_err(state_error("validate environment scope"))?;
        Ok(Self {
            scope,
            labels,
            state,
            backend,
        })
    }

    /// Reuse, adopt, or apply a render under exclusive transition admission.
    ///
    /// Live legacy stacks with matching services can be adopted in place. An
    /// apply publishes Pending before touching the engine and verifies the
    /// post-apply inventory before publishing Active.
    pub fn ensure(
        &self,
        desired: &Desired,
        retention: Retention,
        mode: ApplyMode,
        deadline: Instant,
    ) -> Result<BringUp, Error> {
        let mut gate = self.lock()?;
        self.ensure_under_admission(&mut *gate, desired, retention, mode, deadline, |_, _, _| {
            Ok(())
        })
        .map(|(up, ())| up)
    }

    /// Ensure and attach before another transition can take admission.
    pub fn ensure_held(
        &self,
        desired: &Desired,
        retention: Retention,
        mode: ApplyMode,
        deadline: Instant,
    ) -> Result<(BringUp, Hold<'scope>), Error> {
        let mut gate = self.lock()?;
        let (up, ()) = self.ensure_under_admission(
            &mut *gate,
            desired,
            retention,
            mode,
            deadline,
            |_, _, _| Ok(()),
        )?;
        let hold = self.hold_under_admission(&mut *gate)?;
        Ok((up, hold))
    }

    /// Ensure an environment and run a caller publication under admission before
    /// publishing its active record. Callback errors leave the prior or pending record intact.
    pub fn ensure_with<T>(
        &self,
        desired: &Desired,
        retention: Retention,
        mode: ApplyMode,
        deadline: Instant,
        on_admitted: impl FnOnce(
            &mut dyn StateGuard<'scope>,
            &EnvironmentRecord,
            &BringUp,
        ) -> io::Result<T>,
    ) -> Result<(BringUp, T), Error> {
        let mut gate = self.lock()?;
        self.ensure_under_admission(&mut *gate, desired, retention, mode, deadline, on_admitted)
    }

    fn ensure_under_admission<T>(
        &self,
        gate: &mut dyn StateGuard<'scope>,
        desired: &Desired,
        retention: Retention,
        mode: ApplyMode,
        deadline: Instant,
        on_admitted: impl FnOnce(
            &mut dyn StateGuard<'scope>,
            &EnvironmentRecord,
            &BringUp,
        ) -> io::Result<T>,
    ) -> Result<(BringUp, T), Error> {
        let previous = read(gate)?;
        let before = self.inventory(deadline)?;
        self.check_ownership(previous.as_ref(), &before)?;
        let applied = matches_services(&before, desired, running);
        let matches_render = previous
            .as_ref()
            .and_then(|row| row.desired.as_deref())
            .map_or(mode == ApplyMode::Preserve, |value| {
                value == desired.fingerprint
            });
        let previous_active = previous
            .as_ref()
            .is_some_and(|row| row.state == Lifecycle::Active);
        let verified_adoption = previous.as_ref().is_none_or(|row| {
            row.state == Lifecycle::Active || row.desired.as_deref() == Some(&desired.fingerprint)
        });
        if applied && matches_render && verified_adoption && (previous_active || !held(gate)?) {
            return self.adopt(gate, previous, retention, on_admitted);
        }
        if held(gate)? {
            return Err(Error::Busy);
        }
        if mode == ApplyMode::Preserve && !matches_render && before.iter().any(is_workload) {
            return Err(Error::Refused(
                "existing environment has a different render",
            ));
        }
        if mode == ApplyMode::Preserve && previous.is_none() && before.iter().any(is_live) {
            return Err(Error::Refused(
                "unrecorded live environment has a different service set",
            ));
        }
        let mut record = self.transition(previous, retention)?;
        record.engine.clear_idle_timer();
        write(gate, &record)?;
        remaining(deadline)?;
        self.backend.apply(self.scope.project(), mode, deadline)?;
        let after = self.inventory(deadline)?;
        self.check_ownership(Some(&record), &after)?;
        if !matches_services(&after, desired, running) {
            return Err(Error::Refused(
                "applied environment did not produce the declared running services",
            ));
        }
        let outcome = creation(&before, &after, mode)?;
        record.desired = Some(desired.fingerprint.clone());
        record.state = Lifecycle::Active;
        let value =
            on_admitted(gate, &record, &outcome).map_err(state_error("admit environment"))?;
        write(gate, &record)?;
        Ok((outcome, value))
    }

    fn adopt<T>(
        &self,
        gate: &mut dyn StateGuard<'scope>,
        previous: Option<EnvironmentRecord>,
        requested: Retention,
        on_admitted: impl FnOnce(
            &mut dyn StateGuard<'scope>,
            &EnvironmentRecord,
            &BringUp,
        ) -> io::Result<T>,
    ) -> Result<(BringUp, T), Error> {
        match previous {
            Some(mut record) if record.state == Lifecycle::Active => {
                let promote = requested == Retention::Persistent
                    && record.engine.retention == Retention::Held;
                if promote {
                    record.engine.retention = Retention::Persistent;
                    record.engine.clear_idle_timer();
                }
                let outcome = BringUp::Reused;
                let value = on_admitted(gate, &record, &outcome)
                    .map_err(state_error("admit environment"))?;
                if promote {
                    write(gate, &record)?;
                }
                Ok((outcome, value))
            }
            previous => {
                // A live stack that predates its record may have a persistent owner.
                let retention = if previous.is_none() {
                    Retention::Persistent
                } else {
                    requested
                };
                let mut record = self.transition(previous, retention)?;
                record.state = Lifecycle::Active;
                record.engine.clear_idle_timer();
                let outcome = BringUp::Adopted;
                let value = on_admitted(gate, &record, &outcome)
                    .map_err(state_error("admit environment"))?;
                write(gate, &record)?;
                Ok((outcome, value))
            }
        }
    }

    pub(super) fn lock(&self) -> Result<Box<dyn StateGuard<'scope> + 'scope>, Error> {
        self.state
            .try_lock(self.scope)
            .map_err(state_error("take environment admission"))?
            .ok_or(Error::Busy)
    }

    pub(super) fn transition(
        &self,
        previous: Option<EnvironmentRecord>,
        retention: Retention,
    ) -> Result<EnvironmentRecord, Error> {
        let mut record = previous.unwrap_or_else(|| {
            EnvironmentRecord::new(
                0,
                Lifecycle::Pending,
                None,
                self.backend.target().clone(),
                EngineRecord::new(SCHEMA, retention, self.scope.project()),
            )
        });
        record.generation = record
            .generation
            .checked_add(1)
            .ok_or(Error::Refused("environment generation exhausted"))?;
        record.state = Lifecycle::Pending;
        record.scope = Some(self.scope.clone());
        if retention == Retention::Persistent {
            record.engine.retention = retention;
        }
        Ok(record)
    }
}

pub(super) fn read(gate: &dyn StateGuard<'_>) -> Result<Option<EnvironmentRecord>, Error> {
    gate.read().map_err(state_error("read environment record"))
}

pub(super) fn held(gate: &dyn StateGuard<'_>) -> Result<bool, Error> {
    gate.held()
        .map_err(state_error("observe environment holds"))
}

pub(super) fn write(
    gate: &mut dyn StateGuard<'_>,
    record: &EnvironmentRecord,
) -> Result<(), Error> {
    gate.write(record)
        .map_err(state_error("publish environment record"))
}

fn creation(before: &[Resource], after: &[Resource], mode: ApplyMode) -> Result<BringUp, Error> {
    let mut created = Vec::new();
    let mut attached = Vec::new();
    let mut before: std::collections::BTreeMap<_, _> = before
        .iter()
        .filter(|row| is_workload(row))
        .map(|row| (row.id.as_str(), row))
        .collect();
    for row in after.iter().filter(|row| is_workload(row)) {
        if let Some(previous) = before.remove(row.id.as_str()) {
            if previous.labels != row.labels
                || previous.name != row.name
                || previous.image != row.image
                || previous.image_reference != row.image_reference
            {
                return Err(Error::Refused(
                    "attached workload changed identity during apply",
                ));
            }
            attached.push(row.id.clone());
        } else {
            created.push(row.id.clone());
        }
    }
    if mode == ApplyMode::Preserve && !before.is_empty() {
        return Err(Error::Refused(
            "preserving apply replaced an existing workload",
        ));
    }
    Ok(BringUp::Applied { created, attached })
}
