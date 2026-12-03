//! Gated stop, retirement and idle garbage collection.

use std::collections::BTreeMap;
use std::time::Instant;

use super::backend::remaining;
use super::ops::{held, read, write};
use super::reconcile::is_live;
use super::{Environment, Error, IdleToken, Lifecycle, Resource, ResourceKind, Retention};

/// How explicit retirement treats environment volumes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum VolumePolicy {
    /// Keep all named data volumes.
    #[default]
    Keep,
    /// Remove owned volumes that lack the persistent-data label.
    RemoveEphemeral,
}

/// Why a resource or the whole environment was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeepReason {
    /// A current transition or holder protects the project.
    Held,
    /// Record, checkout, project, owner or lease evidence is foreign or unavailable.
    Foreign,
    /// A persistent environment is exempt from idle GC.
    Persistent,
    /// No current idle deadline has elapsed.
    NotDue,
    /// The idle arm no longer matches the scheduled timer.
    StaleIdleToken,
    /// This volume is labelled as kept data.
    PersistentVolume,
    /// The requested action leaves this resource in place.
    Retained,
}

/// A resource left in place by policy.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct KeptResource {
    /// Resource observed before the operation.
    pub resource: Resource,
    /// Policy that kept it.
    pub reason: KeepReason,
}

/// A resource the backend could not stop or remove.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FailedResource {
    /// Resource observed before the operation.
    pub resource: Resource,
    /// Engine error or failed postcondition.
    pub error: String,
}

/// Observed results of an explicit stop, retirement, or idle GC pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RetireOutcome {
    /// Resources absent after the operation.
    pub removed: Vec<Resource>,
    /// Containers verified stopped or absent after a stop request.
    pub stopped: Vec<Resource>,
    /// Resources left in place, with the reason.
    pub kept: Vec<KeptResource>,
    /// Resources whose requested postcondition could not be established.
    pub failed: Vec<FailedResource>,
    /// Why the operation kept the whole project, when applicable.
    pub blocked: Option<KeepReason>,
}

impl RetireOutcome {
    /// Whether the requested operation had no failures or ownership refusals.
    pub fn ok(&self) -> bool {
        self.failed.is_empty()
            && !matches!(self.blocked, Some(KeepReason::Held | KeepReason::Foreign))
    }

    /// Whether the requested operation had nothing further to change.
    pub fn idempotent(&self) -> bool {
        self.ok() && self.removed.is_empty() && self.stopped.is_empty()
    }

    /// Resources that still need a successful stop or removal.
    pub fn remaining(&self) -> &[FailedResource] {
        &self.failed
    }

    fn keep_all(resources: Vec<Resource>, reason: KeepReason) -> Self {
        Self {
            blocked: Some(reason),
            kept: resources
                .into_iter()
                .map(|resource| KeptResource { resource, reason })
                .collect(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Stop,
    Retire(VolumePolicy),
    Reap {
        now_epoch_ms: u64,
        expected_token: Option<IdleToken>,
    },
}

impl Action {
    fn keep(self, resource: &Resource, persistent: bool) -> Option<KeepReason> {
        match self {
            Self::Retire(policy) if resource.kind == ResourceKind::Volume => {
                if persistent {
                    Some(KeepReason::PersistentVolume)
                } else if policy == VolumePolicy::Keep {
                    Some(KeepReason::Retained)
                } else {
                    None
                }
            }
            Self::Retire(_) => None,
            Self::Stop | Self::Reap { .. } if is_live(resource) => None,
            Self::Stop | Self::Reap { .. } => Some(KeepReason::Retained),
        }
    }

    fn done(self, observed: Option<&Resource>) -> bool {
        match self {
            Self::Retire(_) => observed.is_none(),
            Self::Stop | Self::Reap { .. } => observed.is_none_or(|row| !is_live(row)),
        }
    }
}

impl Environment<'_> {
    /// Stop owned containers and keep their resources. Existing holders and
    /// foreign or unproven ownership refuse the transition.
    pub fn stop(&self, deadline: Instant) -> Result<RetireOutcome, Error> {
        self.teardown(Action::Stop, deadline)
    }

    /// Retire owned project resources in dependency order.
    ///
    /// Retains persistent volumes and verifies each requested removal against
    /// a fresh inventory before reporting success.
    pub fn retire(&self, volumes: VolumePolicy, deadline: Instant) -> Result<RetireOutcome, Error> {
        self.teardown(Action::Retire(volumes), deadline)
    }

    /// Reap a held environment whose current idle deadline has expired.
    ///
    /// Checks the deadline and holders under the same admission as stop. The
    /// operation keeps container and volume data, so a later ensure can resume.
    pub fn gc(&self, now_epoch_ms: u64, deadline: Instant) -> Result<RetireOutcome, Error> {
        self.gc_with_token(now_epoch_ms, None, deadline)
    }

    /// Reap only if the current idle arm matches the supplied token.
    pub fn gc_with_token(
        &self,
        now_epoch_ms: u64,
        expected_token: Option<&IdleToken>,
        deadline: Instant,
    ) -> Result<RetireOutcome, Error> {
        self.teardown(
            Action::Reap {
                now_epoch_ms,
                expected_token: expected_token.copied(),
            },
            deadline,
        )
    }

    fn teardown(&self, action: Action, deadline: Instant) -> Result<RetireOutcome, Error> {
        let mut gate = match self.lock() {
            Ok(gate) => gate,
            Err(Error::Busy) => return Ok(RetireOutcome::keep_all(Vec::new(), KeepReason::Held)),
            Err(error) => return Err(error),
        };
        if held(&*gate)? {
            return Ok(RetireOutcome::keep_all(Vec::new(), KeepReason::Held));
        }
        let previous = read(&*gate)?;
        if previous
            .as_ref()
            .is_some_and(|row| !row.belongs_to(self.scope, self.backend.target()))
        {
            return Ok(RetireOutcome::keep_all(Vec::new(), KeepReason::Foreign));
        }
        if let Action::Reap {
            now_epoch_ms,
            expected_token,
        } = action
        {
            if expected_token.is_some_and(|token| {
                previous
                    .as_ref()
                    .and_then(|row| row.engine.idle_reap_activity)
                    .as_ref()
                    != Some(token.as_bytes())
            }) {
                return Ok(RetireOutcome::keep_all(
                    Vec::new(),
                    KeepReason::StaleIdleToken,
                ));
            }
            if let Some(reason) = reap_refusal(previous.as_ref(), now_epoch_ms) {
                return Ok(RetireOutcome::keep_all(Vec::new(), reason));
            }
        }
        let before = self.inventory(deadline)?;
        if self.check_ownership(previous.as_ref(), &before).is_err() {
            return Ok(RetireOutcome::keep_all(before, KeepReason::Foreign));
        }
        let (mut outcome, attempted) = self.retire_plan(before, action);
        if attempted.is_empty()
            && previous
                .as_ref()
                .is_none_or(|row| row.state == Lifecycle::Stopped)
        {
            return Ok(outcome);
        }
        let retention = previous
            .as_ref()
            .map_or(Retention::Persistent, |row| row.engine.retention);
        let mut record = self.transition(previous, retention)?;
        write(&mut *gate, &record)?;
        if !attempted.is_empty() {
            self.execute_retirement(action, &attempted, &record, deadline, &mut outcome)?;
        }
        if outcome.ok() {
            record.state = Lifecycle::Stopped;
            record.engine.clear_idle_timer();
            write(&mut *gate, &record)?;
        }
        Ok(outcome)
    }

    fn retire_plan(&self, before: Vec<Resource>, action: Action) -> (RetireOutcome, Vec<Resource>) {
        let mut outcome = RetireOutcome::default();
        let mut attempted = Vec::new();
        for resource in before {
            let persistent = self.labels.is_persistent(&resource.labels);
            if let Some(reason) = action.keep(&resource, persistent) {
                outcome.kept.push(KeptResource { resource, reason });
            } else {
                attempted.push(resource);
            }
        }
        (outcome, attempted)
    }

    fn execute_retirement(
        &self,
        action: Action,
        attempted: &[Resource],
        record: &super::EnvironmentRecord,
        deadline: Instant,
        outcome: &mut RetireOutcome,
    ) -> Result<(), Error> {
        // Inventory is sorted in dependency order, with containers before
        // networks and volumes. The adapter rechecks each identity at use.
        let mut errors = BTreeMap::new();
        for resource in attempted {
            let result = remaining(deadline).and_then(|_| match action {
                Action::Retire(_) => self.backend.remove(resource, deadline),
                Action::Stop | Action::Reap { .. } => self.backend.stop(resource, deadline),
            });
            if let Err(error) = result {
                errors.insert(resource.identity(), error.to_string());
            }
        }

        let after = self.inventory(deadline)?;
        let listed: BTreeMap<_, _> = after.iter().map(|row| (row.identity(), row)).collect();
        for resource in attempted {
            if action.done(listed.get(&resource.identity()).copied()) {
                match action {
                    Action::Retire(_) => outcome.removed.push(resource.clone()),
                    Action::Stop | Action::Reap { .. } => outcome.stopped.push(resource.clone()),
                }
            } else {
                outcome.failed.push(FailedResource {
                    resource: resource.clone(),
                    error: errors.remove(&resource.identity()).unwrap_or_else(|| {
                        "requested state was not observed after the operation".to_owned()
                    }),
                });
            }
        }
        if self.check_ownership(Some(record), &after).is_err() {
            outcome.blocked = Some(KeepReason::Foreign);
        } else {
            // A replacement or new live workload can appear while the backend
            // runs. It was outside the operation's observed starting inventory.
            for resource in after.iter().filter(|row| is_live(row)) {
                if !attempted
                    .iter()
                    .any(|row| row.identity() == resource.identity())
                {
                    outcome.failed.push(FailedResource {
                        resource: resource.clone(),
                        error: "a new live workload appeared during teardown".to_owned(),
                    });
                }
            }
        }
        Ok(())
    }
}

fn reap_refusal(
    record: Option<&super::EnvironmentRecord>,
    now_epoch_ms: u64,
) -> Option<KeepReason> {
    match record {
        Some(record) if record.engine.retention == Retention::Persistent => {
            Some(KeepReason::Persistent)
        }
        Some(record)
            if record.state != Lifecycle::Stopped
                && record
                    .engine
                    .idle_reap_after_epoch_ms
                    .is_some_and(|at| at <= now_epoch_ms) =>
        {
            None
        }
        _ => Some(KeepReason::NotDue),
    }
}
