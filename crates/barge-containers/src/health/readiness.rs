//! Bounded waits for a probe to pass.
//!
//! A wait makes attempts until one passes, a definite HTTP status ends it, the
//! caller cancels it, or its total budget runs out. No attempt starts after the
//! budget, and each attempt's timeout is cut to the time left, so the wait ends
//! close to its budget rather than a full probe timeout after it.

use std::thread;
use std::time::{Duration, Instant};

use super::{run_attempt, system_resolve, validate, CommandProbeTransport};
use super::{HealthError, HealthProbe, ProbeFailure, ProbeOutcome, Resolver};

/// The longest a pause runs before it checks for cancellation again.
const CANCEL_CHECK: Duration = Duration::from_millis(10);

/// How long a readiness wait may run and how often it retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadinessBudget {
    /// Overall deadline for the wait.
    pub total: Duration,
    /// Pause between a failed attempt and the next one.
    pub poll_interval: Duration,
}

/// The probe a readiness wait repeats, and the budget it runs under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadinessConfig {
    /// The probe to repeat. Its timeout bounds each attempt.
    pub probe: HealthProbe,
    /// The wait's overall deadline and pause between attempts.
    pub budget: ReadinessBudget,
}

/// Reported before each attempt, so a caller can name the attempt in flight
/// and the failure before it.
#[derive(Debug)]
#[non_exhaustive]
pub struct ReadinessProgress<'a> {
    /// The attempt about to run, starting at 1.
    pub attempt: u32,
    /// Time since the wait began.
    pub elapsed: Duration,
    /// The previous attempt's failure, if it failed.
    pub last_failure: Option<&'a ProbeFailure>,
}

/// How a readiness wait ended.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadinessOutcome {
    /// A probe passed.
    Ready {
        /// Attempts made, including the passing one.
        attempts: u32,
    },
    /// The caller cancelled the wait before it became ready.
    Cancelled {
        /// Attempts made before cancellation.
        attempts: u32,
    },
    /// The service answered a definite HTTP status outside the accepted set,
    /// so the wait ended without spending its budget.
    StatusMismatch {
        /// The status the service answered.
        status: u16,
        /// Attempts made, including the one that answered.
        attempts: u32,
    },
    /// The budget ran out before a probe passed.
    TimedOut {
        /// Attempts made.
        attempts: u32,
        /// The most recent failure that was not just the budget ending an
        /// attempt early. `None` when no attempt produced one.
        last_failure: Option<ProbeFailure>,
    },
}

/// Repeat `config.probe` until it passes, a definite HTTP status ends the
/// wait, `cancel` returns true, or the budget runs out.
///
/// `cancel` is checked before each attempt and during each pause, so a
/// cancellation takes effect within one attempt's timeout. `progress` runs
/// before each attempt; cancellation and the remaining budget are checked again
/// after it, so a slow callback cannot start an attempt past the budget.
/// Command probes run on the local host through `transport`; TCP and HTTP
/// probes ignore it.
///
/// An invalid probe spec is an error before any attempt. A command that
/// cannot start is also an error, since no later attempt would differ.
pub fn wait_until_ready<T: CommandProbeTransport + ?Sized>(
    config: &ReadinessConfig,
    transport: &T,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&ReadinessProgress<'_>),
) -> Result<ReadinessOutcome, HealthError> {
    wait_with_resolver(config, transport, cancel, progress, system_resolve)
}

/// [`wait_until_ready`] with the resolver supplied, so tests can stall name
/// resolution.
pub(crate) fn wait_with_resolver<T: CommandProbeTransport + ?Sized>(
    config: &ReadinessConfig,
    transport: &T,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&ReadinessProgress<'_>),
    resolver: Resolver,
) -> Result<ReadinessOutcome, HealthError> {
    validate(&config.probe)?;
    let started = Instant::now();
    let budget = config.budget;
    let mut attempts = 0_u32;
    let mut last_failure: Option<ProbeFailure> = None;
    loop {
        if cancel() {
            return Ok(ReadinessOutcome::Cancelled { attempts });
        }
        if remaining_budget(budget, started).is_none() {
            return Ok(ReadinessOutcome::TimedOut {
                attempts,
                last_failure,
            });
        }
        progress(&ReadinessProgress {
            attempt: attempts + 1,
            elapsed: started.elapsed(),
            last_failure: last_failure.as_ref(),
        });
        // The callback may have cancelled the wait or used up the budget, so
        // both are checked again before this attempt starts.
        if cancel() {
            return Ok(ReadinessOutcome::Cancelled { attempts });
        }
        let Some(left) = remaining_budget(budget, started) else {
            return Ok(ReadinessOutcome::TimedOut {
                attempts,
                last_failure,
            });
        };
        attempts += 1;
        let timeout = config.probe.timeout.min(left);
        let cut_by_budget = timeout < config.probe.timeout;
        match run_attempt(&config.probe.kind, timeout, transport, resolver)? {
            ProbeOutcome::Ready => return Ok(ReadinessOutcome::Ready { attempts }),
            // A definite answer cannot change while the budget runs, so the
            // wait ends now with the status the service gave.
            ProbeOutcome::StatusMismatch(status) => {
                return Ok(ReadinessOutcome::StatusMismatch { status, attempts });
            }
            // An attempt the budget cut short that then ran out of time says
            // nothing about the probe, so it does not replace the real failure
            // before it.
            ProbeOutcome::NotReady(ProbeFailure::TimedOut) if cut_by_budget => {}
            ProbeOutcome::NotReady(failure) => last_failure = Some(failure),
        }
        let pause_for = budget
            .poll_interval
            .min(remaining_budget(budget, started).unwrap_or_default());
        if pause(pause_for, cancel) {
            return Ok(ReadinessOutcome::Cancelled { attempts });
        }
    }
}

/// The budget left, or `None` once it is spent.
fn remaining_budget(budget: ReadinessBudget, started: Instant) -> Option<Duration> {
    budget
        .total
        .checked_sub(started.elapsed())
        .filter(|left| !left.is_zero())
}

/// Sleep for `duration`, returning `true` early if `cancel` fires.
fn pause(duration: Duration, cancel: &dyn Fn() -> bool) -> bool {
    let until = Instant::now() + duration;
    loop {
        if cancel() {
            return true;
        }
        let Some(left) = until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
            return false;
        };
        thread::sleep(left.min(CANCEL_CHECK));
    }
}

#[cfg(test)]
#[path = "readiness/tests.rs"]
mod tests;
