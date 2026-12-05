//! Bounded waits for a probe to pass.
//!
//! A wait makes attempts until one passes, a definite HTTP status ends it, the
//! caller cancels it, or its total budget runs out. No attempt starts after the
//! budget, and each attempt's timeout is cut to the time left, so the wait ends
//! close to its budget rather than a full probe timeout after it.

use std::thread;
use std::time::{Duration, Instant};

use super::{run_attempt, validate, CommandProbeTransport};
use super::{HealthError, HealthProbe, ProbeFailure, ProbeOutcome};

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
/// An invalid probe spec is an error before any attempt, including a host that
/// is neither an IP address nor `localhost`. A command that cannot start is also
/// an error, since no later attempt would differ.
pub fn wait_until_ready<T: CommandProbeTransport + ?Sized>(
    config: &ReadinessConfig,
    transport: &T,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&ReadinessProgress<'_>),
) -> Result<ReadinessOutcome, HealthError> {
    validate(&config.probe)?;
    let probe = &config.probe;
    wait(config.budget, transport, cancel, progress, &mut || {
        Ok(probe.clone())
    })
}

/// Like [`wait_until_ready`], but `resolve` supplies the probe for each attempt,
/// so a caller can look up a name or rotate candidate addresses on every poll.
///
/// `resolve` runs on the calling thread before each attempt, after `progress`
/// and the cancellation and budget checks. Barge cannot bound a lookup that
/// `resolve` makes, so the caller bounds it. An `Err` is an attempt that did not
/// pass, reported as its [`ProbeFailure`] and retried until the budget ends.
/// A probe that `resolve` returns is validated before its attempt, and an
/// invalid one ends the wait with [`HealthError::InvalidSpec`], as an invalid
/// probe does for [`wait_until_ready`].
pub fn wait_until_ready_with<T: CommandProbeTransport + ?Sized>(
    budget: ReadinessBudget,
    transport: &T,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&ReadinessProgress<'_>),
    resolve: &mut dyn FnMut() -> Result<HealthProbe, ProbeFailure>,
) -> Result<ReadinessOutcome, HealthError> {
    wait(budget, transport, cancel, progress, resolve)
}

/// The shared bounded loop behind both entry points.
fn wait<T: CommandProbeTransport + ?Sized>(
    budget: ReadinessBudget,
    transport: &T,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&ReadinessProgress<'_>),
    resolve: &mut dyn FnMut() -> Result<HealthProbe, ProbeFailure>,
) -> Result<ReadinessOutcome, HealthError> {
    let started = Instant::now();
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
        if remaining_budget(budget, started).is_none() {
            return Ok(ReadinessOutcome::TimedOut {
                attempts,
                last_failure,
            });
        }
        let (outcome, cut_by_budget) = match resolve() {
            Ok(probe) => {
                validate(&probe)?;
                // Resolving may take time, so the budget is read again for
                // the timeout this attempt gets.
                let Some(left) = remaining_budget(budget, started) else {
                    return Ok(ReadinessOutcome::TimedOut {
                        attempts,
                        last_failure,
                    });
                };
                attempts += 1;
                let timeout = probe.timeout.min(left);
                let cut_by_budget = timeout < probe.timeout;
                (run_attempt(&probe, timeout, transport)?, cut_by_budget)
            }
            Err(failure) => {
                attempts += 1;
                (ProbeOutcome::NotReady(failure), false)
            }
        };
        match outcome {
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
    let until = Instant::now().checked_add(duration);
    loop {
        if cancel() {
            return true;
        }
        let left = match until {
            Some(until) => match until
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
            {
                Some(left) => left,
                None => return false,
            },
            None => CANCEL_CHECK,
        };
        thread::sleep(left.min(CANCEL_CHECK));
    }
}

#[cfg(test)]
#[path = "readiness/tests.rs"]
mod tests;
