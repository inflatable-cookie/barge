//! Attach an active generation and arm idle GC on the last release.

use std::io;

use super::ops::{held, read, state_error, write};
use super::{
    Environment, EnvironmentState, Error, HoldGuard, Lifecycle, Retention, Scope, StateGuard,
};

/// A scoped hold. Keeping it alive prevents destructive transitions.
#[must_use = "hold the guard while using the environment"]
#[derive(Debug)]
pub struct Hold<'state> {
    state: &'state dyn EnvironmentState,
    scope: Scope,
    generation: u64,
    guard: Option<Box<dyn HoldGuard + 'state>>,
}

impl<'state> Environment<'state> {
    /// Attach to an active record and invalidate a previously armed idle timer.
    pub fn hold(&self) -> Result<Hold<'state>, Error> {
        let mut gate = self.lock()?;
        self.hold_under_admission(&mut *gate)
    }

    pub(super) fn hold_under_admission(
        &self,
        gate: &mut dyn StateGuard<'state>,
    ) -> Result<Hold<'state>, Error> {
        let Some(mut record) = read(gate)? else {
            return Err(Error::Refused("environment has no active record"));
        };
        if record.state != Lifecycle::Active
            || !record.belongs_to(self.scope, self.backend.target())
        {
            return Err(Error::Refused("environment record is inactive or foreign"));
        }
        let guard = gate.hold().map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                Error::Busy
            } else {
                state_error("hold environment")(error)
            }
        })?;
        if record.engine.retention == Retention::Held {
            let mut activity = [0u8; 16];
            getrandom::fill(&mut activity).map_err(|error| {
                state_error("identify environment hold")(std::io::Error::other(error))
            })?;
            // State adapters can use the activity marker to invalidate a prior idle arm.
            // Standalone GC observes the latest deadline directly under admission.
            record.engine.idle_reap_activity = Some(activity);
            record.engine.clear_idle_timer();
            write(gate, &record)?;
        }
        Ok(Hold {
            state: self.state,
            scope: self.scope.clone(),
            generation: record.generation,
            guard: Some(guard),
        })
    }

    /// Release a hold and, when it was the last, arm idle GC for a held stack.
    ///
    /// The deadline is in Unix epoch milliseconds. Dropping a hold without
    /// calling release also unlocks it, leaving idle GC unarmed.
    pub fn release(&self, hold: &mut Hold<'_>, idle_after_epoch_ms: u64) -> Result<(), Error> {
        if !std::ptr::addr_eq(self.state, hold.state) || &hold.scope != self.scope {
            return Err(Error::Refused("hold belongs to a different environment"));
        }
        let mut gate = self.lock()?;
        let guard = hold
            .guard
            .take()
            .ok_or(Error::Refused("hold was already released"))?;
        drop(guard);
        if let Some(mut record) = read(&*gate)? {
            if record.state == Lifecycle::Active
                && record.generation == hold.generation
                && record.belongs_to(self.scope, self.backend.target())
                && record.engine.retention == Retention::Held
                && !held(&*gate)?
            {
                record.engine.idle_reap_after_epoch_ms = Some(idle_after_epoch_ms);
                write(&mut *gate, &record)?;
            }
        }
        Ok(())
    }
}
