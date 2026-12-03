//! Attach an active generation and arm idle GC on the last release.

use std::io;

use super::ops::{held, read, state_error, write};
use super::{
    Environment, EnvironmentState, Error, HoldGuard, IdleToken, Lifecycle, Retention, Scope,
    StateGuard,
};

/// Caller-owned opaque holder identity.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HolderId(String);

impl HolderId {
    /// Construct a non-empty identity.
    pub fn new(id: impl Into<String>) -> io::Result<Self> {
        let id = id.into();
        if id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "holder ID is empty",
            ));
        }
        Ok(Self(id))
    }
    /// Return the caller's identity unchanged.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How a custody adapter attaches an identified holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttachMode {
    /// Create an exclusive holder.
    Exclusive,
    /// Create a shared holder.
    Shared,
    /// Attach to an existing holder for recovery.
    AttachExisting,
}

/// A scoped hold. Keeping it alive prevents destructive transitions.
#[must_use = "hold the guard while using the environment"]
#[derive(Debug)]
pub struct Hold<'state> {
    state: &'state dyn EnvironmentState,
    scope: Scope,
    generation: u64,
    guard: Option<Box<dyn HoldGuard + 'state>>,
    holder_id: Option<HolderId>,
}

impl Hold<'_> {
    /// The caller identity, if this was an identified hold.
    pub fn holder_id(&self) -> Option<&HolderId> {
        self.holder_id.as_ref()
    }
}

impl<'state> Environment<'state> {
    /// Attach to an active record and invalidate a previously armed idle timer.
    pub fn hold(&self) -> Result<Hold<'state>, Error> {
        let mut gate = self.lock()?;
        self.hold_under_admission(&mut *gate)
    }

    /// Attach a caller-identified holder under admission.
    pub fn hold_identified(
        &self,
        holder: &HolderId,
        mode: AttachMode,
    ) -> Result<Hold<'state>, Error> {
        let mut gate = self.lock()?;
        self.attach_under_admission(&mut *gate, Some((holder, mode)))
    }

    pub(super) fn hold_under_admission(
        &self,
        gate: &mut dyn StateGuard<'state>,
    ) -> Result<Hold<'state>, Error> {
        self.attach_under_admission(gate, None)
    }

    fn attach_under_admission(
        &self,
        gate: &mut dyn StateGuard<'state>,
        identified: Option<(&HolderId, AttachMode)>,
    ) -> Result<Hold<'state>, Error> {
        let Some(mut record) = read(gate)? else {
            return Err(Error::Refused("environment has no active record"));
        };
        if record.state != Lifecycle::Active
            || !record.belongs_to(self.scope, self.backend.target())
        {
            return Err(Error::Refused("environment record is inactive or foreign"));
        }
        let guard = match identified {
            Some((holder, mode)) => gate.hold_identified(holder, mode),
            None => gate.hold(),
        }
        .map_err(|error| {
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
            holder_id: identified.map(|(holder, _)| holder.clone()),
        })
    }

    /// Release a hold and, when it was the last, arm idle GC for a held stack.
    ///
    /// The deadline is in Unix epoch milliseconds. Dropping a hold without
    /// calling release also unlocks it, leaving idle GC unarmed.
    pub fn release(&self, hold: &mut Hold<'_>, idle_after_epoch_ms: u64) -> Result<(), Error> {
        self.release_and_arm(hold, idle_after_epoch_ms).map(|_| ())
    }

    /// Release a hold and return the identity of a newly armed idle timer.
    pub fn release_and_arm(
        &self,
        hold: &mut Hold<'_>,
        idle_after_epoch_ms: u64,
    ) -> Result<Option<IdleToken>, Error> {
        if !std::ptr::addr_eq(self.state, hold.state) || &hold.scope != self.scope {
            return Err(Error::Refused("hold belongs to a different environment"));
        }
        let mut gate = self.lock()?;
        let guard = hold
            .guard
            .take()
            .ok_or(Error::Refused("hold was already released"))?;
        drop(guard);
        self.arm_if_idle(&mut *gate, Some(hold.generation), idle_after_epoch_ms)
    }

    /// Release a named holder through the custody adapter, then arm if idle.
    pub fn release_identified(
        &self,
        holder: &HolderId,
        idle_after_epoch_ms: u64,
    ) -> Result<Option<IdleToken>, Error> {
        let mut gate = self.lock()?;
        let record = read(&*gate)?.ok_or(Error::Refused("environment has no active record"))?;
        if record.state != Lifecycle::Active
            || !record.belongs_to(self.scope, self.backend.target())
        {
            return Err(Error::Refused("environment record is inactive or foreign"));
        }
        if !gate
            .release_identified(holder)
            .map_err(state_error("release identified holder"))?
        {
            return Ok(None);
        }
        self.arm_if_idle(&mut *gate, None, idle_after_epoch_ms)
    }

    fn arm_if_idle(
        &self,
        gate: &mut dyn StateGuard<'state>,
        generation: Option<u64>,
        idle_after_epoch_ms: u64,
    ) -> Result<Option<IdleToken>, Error> {
        if let Some(mut record) = read(gate)? {
            if record.state == Lifecycle::Active
                && generation.is_none_or(|value| record.generation == value)
                && record.belongs_to(self.scope, self.backend.target())
                && record.engine.retention == Retention::Held
                && !held(gate)?
            {
                let mut bytes = [0; 16];
                getrandom::fill(&mut bytes)
                    .map_err(|error| state_error("identify idle timer")(io::Error::other(error)))?;
                let token = IdleToken::from_bytes(bytes);
                record.engine.idle_reap_activity = Some(bytes);
                record.engine.idle_reap_after_epoch_ms = Some(idle_after_epoch_ms);
                write(gate, &record)?;
                return Ok(Some(token));
            }
        }
        Ok(None)
    }
}
