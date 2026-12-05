//! Wake-window timing and daemon readiness polling for remote runs.

use std::fmt;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use super::{is_cancelled, millis, Error, ErrorKind, PowerState, Result};

const WAKE_POLL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AwakePolicy {
    AcceptAwakeAnswer,
    RequireAnswerInWindow,
}

pub(super) trait WakeClock: fmt::Debug + Sync {
    fn now(&self) -> Instant;
    fn sleep(&self, delay: Duration);
}

#[derive(Debug)]
struct SystemWakeClock;

impl WakeClock for SystemWakeClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct WakeWindow<'a> {
    clock: &'a dyn WakeClock,
    started: Instant,
    timeout: Duration,
}

impl WakeWindow<'static> {
    pub(super) fn start(timeout: Duration) -> Self {
        Self::with_clock(timeout, &SystemWakeClock)
    }
}

impl<'a> WakeWindow<'a> {
    pub(super) fn with_clock(timeout: Duration, clock: &'a dyn WakeClock) -> Self {
        Self {
            clock,
            started: clock.now(),
            timeout,
        }
    }

    pub(super) fn remaining(self) -> Duration {
        self.timeout.saturating_sub(self.elapsed())
    }

    pub(super) fn elapsed(self) -> Duration {
        self.clock.now().saturating_duration_since(self.started)
    }
}

pub(super) struct WakeWait<'a> {
    machine: &'a str,
    window: WakeWindow<'a>,
    waking_ms: &'a mut Option<u64>,
    cancelled: Option<&'a AtomicBool>,
    readiness: &'a str,
    last_error: Option<String>,
    awake_policy: AwakePolicy,
}

impl<'a> WakeWait<'a> {
    pub(super) fn after_wake(
        machine: &'a str,
        window: WakeWindow<'a>,
        waking_ms: &'a mut Option<u64>,
        cancelled: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            machine,
            window,
            waking_ms,
            cancelled,
            readiness: "answer",
            last_error: None,
            awake_policy: AwakePolicy::AcceptAwakeAnswer,
        }
    }

    pub(super) fn for_sync_retry(
        machine: &'a str,
        window: WakeWindow<'a>,
        waking_ms: &'a mut Option<u64>,
        cancelled: Option<&'a AtomicBool>,
        last_error: String,
    ) -> Self {
        Self {
            machine,
            window,
            waking_ms,
            cancelled,
            readiness: "become ready for syncing",
            last_error: Some(last_error),
            awake_policy: AwakePolicy::RequireAnswerInWindow,
        }
    }
}

pub(super) fn wait_until_awake<T>(
    mut probe: impl FnMut() -> Result<(PowerState, T)>,
    mut wait: WakeWait<'_>,
) -> Result<T> {
    let mut first_probe = true;
    loop {
        record_waking_time(wait.window, wait.waking_ms);
        if is_cancelled(wait.cancelled) {
            return Err(Error::refused("wake cancelled"));
        }
        if wait.window.remaining().is_zero()
            && !(first_probe && wait.awake_policy == AwakePolicy::AcceptAwakeAnswer)
        {
            return Err(wake_timeout_error(
                wait.machine,
                wait.readiness,
                wait.last_error.as_deref(),
            ));
        }
        first_probe = false;
        match probe() {
            Ok((state, value)) if state != PowerState::Asleep => {
                record_waking_time(wait.window, wait.waking_ms);
                if wait.window.remaining().is_zero()
                    && wait.awake_policy == AwakePolicy::RequireAnswerInWindow
                {
                    return Err(wake_timeout_error(
                        wait.machine,
                        wait.readiness,
                        wait.last_error.as_deref(),
                    ));
                }
                return Ok(value);
            }
            Err(error) if error.kind() == ErrorKind::Unreachable && !error.response_received() => {
                wait.last_error = Some(error.message().to_owned());
            }
            Err(error) => return Err(error),
            _ => {}
        }
        record_waking_time(wait.window, wait.waking_ms);
        let remaining = wait.window.remaining();
        if remaining.is_zero() {
            return Err(wake_timeout_error(
                wait.machine,
                wait.readiness,
                wait.last_error.as_deref(),
            ));
        }
        wait.window.clock.sleep(remaining.min(WAKE_POLL));
    }
}

pub(super) fn record_waking_time(window: WakeWindow<'_>, waking_ms: &mut Option<u64>) {
    *waking_ms = millis(window.elapsed());
}

pub(super) fn sleep_wake_poll(window: WakeWindow<'_>) {
    let remaining = window.remaining();
    if !remaining.is_zero() {
        window.clock.sleep(remaining.min(WAKE_POLL));
    }
}

pub(super) fn wake_timeout_error(
    machine: &str,
    readiness: &str,
    last_error: Option<&str>,
) -> Error {
    let detail = last_error.map_or_else(String::new, |error| format!(": {error}"));
    Error::new(
        ErrorKind::Unreachable,
        format!("{machine} did not {readiness} after wake{detail}"),
    )
}
