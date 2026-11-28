//! Power: one pending action, a deadline, and a backend that performs exactly
//! three things.
//!
//! [`PowerBackend`] is the seam. On Linux the implementation asks logind over
//! D-Bus for `Suspend`, `Reboot` or `PowerOff`; it never runs a command and the
//! request body cannot name a method, because [`PowerActionKind`] is a closed
//! enum. [`Clock`] is the other seam: tests advance a fake clock instead of
//! sleeping.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use barge_machine::{Pending, PowerActionKind, MAX_POWER_DELAY_S};

use crate::{Error, Result};

/// What the daemon performs when a countdown fires, and the idle-sleep lock it
/// can hold while a run is active.
pub trait PowerBackend: Send + Sync + 'static {
    /// Ask for `action`. Returns once the backend has accepted it, with the
    /// transition to wait on. Acceptance is not the end: a backend may delay the
    /// action, so the transition is what says when it has happened.
    fn perform(&self, action: PowerActionKind) -> Result<Box<dyn PowerTransition>>;

    /// Take a `sleep:idle` block inhibitor. It stops automatic idle suspend for
    /// as long as the returned value lives. Explicit power actions are refused by
    /// the daemon itself while a run is active, so they never rely on this lock.
    fn inhibit_idle_sleep(&self, why: &str) -> Result<IdleInhibitor>;
}

/// An accepted power action, watched until it ends.
pub trait PowerTransition: Send {
    /// Block until the transition has ended, and say how. `stopping` is set when
    /// the daemon is stopping; a wait that sees it returns
    /// [`TransitionEnd::Interrupted`] rather than blocking the daemon's shutdown.
    fn wait(self: Box<Self>, stopping: &AtomicBool) -> TransitionEnd;
}

/// How a power transition ended, as far as the daemon can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionEnd {
    /// The action happened and the daemon is running again. For a sleep, that
    /// is the resume.
    Completed,
    /// The action did not happen, so the daemon can accept runs again. This
    /// covers a refused call, an action logind never started, and a restart or
    /// shutdown that logind ended without stopping the daemon.
    Failed(String),
    /// The daemon stopped while the transition was still open. Nothing is left
    /// to count down.
    Interrupted,
}

/// A transition that had already ended when it was accepted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Settled;

impl PowerTransition for Settled {
    fn wait(self: Box<Self>, _stopping: &AtomicBool) -> TransitionEnd {
        TransitionEnd::Completed
    }
}

/// How often a transition re-checks what logind has reported, and so how
/// quickly `stop` ends a wait.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long logind may take to start an accepted action. Its own limit on a
/// delay held by another process is five seconds by default, so this is slack.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// How many start and end notices logind has sent for one kind of action.
/// logind sends a start when a sleep or a restart or shutdown begins, and an end
/// when a sleep resumes or a restart or shutdown ends without stopping the
/// daemon. The count only grows, so a notice sent while nothing is looking is
/// still counted against the action that caused it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) starts: u64,
    pub(crate) ends: u64,
}

/// Follow an accepted action through the notices logind sends for it. `base` is
/// the count taken before the call, so only notices after it are this action's.
/// The transition settles once a start and an end have both arrived since
/// `base`, however long ago they arrived. `counts` reads the current count.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn settle(
    action: PowerActionKind,
    base: Counts,
    counts: &mut dyn FnMut() -> std::result::Result<Counts, String>,
    stopping: &AtomicBool,
    start_timeout: Duration,
    poll: Duration,
) -> TransitionEnd {
    let deadline = Instant::now() + start_timeout;
    loop {
        if stopping.load(Ordering::SeqCst) {
            return TransitionEnd::Interrupted;
        }
        let now = match counts() {
            Ok(now) => now,
            Err(reason) => {
                return TransitionEnd::Failed(format!(
                    "cannot follow logind's notices for the {}: {reason}",
                    action.as_str()
                ));
            }
        };
        let started = now.starts > base.starts;
        let ended = now.ends > base.ends;
        if started && ended {
            return match action {
                PowerActionKind::Sleep => TransitionEnd::Completed,
                PowerActionKind::Restart | PowerActionKind::Shutdown => {
                    TransitionEnd::Failed(format!(
                        "logind ended the {} without stopping the daemon",
                        action.as_str()
                    ))
                }
            };
        }
        if !started && Instant::now() >= deadline {
            return TransitionEnd::Failed(format!(
                "logind did not start the {} within {}s",
                action.as_str(),
                start_timeout.as_secs()
            ));
        }
        std::thread::sleep(poll);
    }
}

/// A held logind inhibitor. logind releases it when its file descriptor closes,
/// so dropping this value releases the lock, and a crashed daemon releases it
/// too.
pub struct IdleInhibitor {
    _lock: Box<dyn Send>,
}

impl IdleInhibitor {
    pub fn new(lock: impl Send + 'static) -> Self {
        Self {
            _lock: Box::new(lock),
        }
    }
}

impl fmt::Debug for IdleInhibitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdleInhibitor").finish_non_exhaustive()
    }
}

/// The deadline's source of truth.
pub trait Clock: Send + Sync + 'static {
    fn now_unix_ms(&self) -> u64;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }
}

/// Why a power request was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    /// One action is already counting down.
    Pending(Pending),
    /// The delay is longer than the daemon accepts.
    DelayTooLong { limit: u32 },
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending(pending) => write!(
                f,
                "a {} is already pending until {}",
                pending.action.as_str(),
                pending.deadline_unix_ms
            ),
            Self::DelayTooLong { limit } => {
                write!(f, "delay must be 0-{limit} seconds")
            }
        }
    }
}

/// The logind method for an action. The match is exhaustive, so the daemon can
/// only ever ask logind for these three.
pub fn logind_method(action: PowerActionKind) -> &'static str {
    match action {
        PowerActionKind::Sleep => "Suspend",
        PowerActionKind::Restart => "Reboot",
        PowerActionKind::Shutdown => "PowerOff",
    }
}

#[derive(Debug)]
struct Shared {
    pending: Mutex<Option<Pending>>,
    changed: Condvar,
    stopped: AtomicBool,
    /// Set while the pending action's backend call is in flight. Written only
    /// under the `pending` lock, so a reader holding that lock sees it exactly.
    firing: AtomicBool,
}

/// One pending power action at a time, with a cancellable countdown.
#[derive(Clone)]
pub struct PowerController {
    shared: Arc<Shared>,
    backend: Arc<dyn PowerBackend>,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for PowerController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PowerController")
            .field("pending", &self.pending())
            .finish_non_exhaustive()
    }
}

impl PowerController {
    pub fn new(backend: Arc<dyn PowerBackend>, clock: Arc<dyn Clock>) -> Self {
        Self {
            shared: Arc::new(Shared {
                pending: Mutex::new(None),
                changed: Condvar::new(),
                stopped: AtomicBool::new(false),
                firing: AtomicBool::new(false),
            }),
            backend,
            clock,
        }
    }

    /// Accept a countdown, or refuse because one is already running.
    pub fn request(
        &self,
        action: PowerActionKind,
        delay_s: u32,
    ) -> std::result::Result<Pending, RequestError> {
        if delay_s > MAX_POWER_DELAY_S {
            return Err(RequestError::DelayTooLong {
                limit: MAX_POWER_DELAY_S,
            });
        }
        let mut pending = self.lock();
        if let Some(current) = pending.as_ref() {
            return Err(RequestError::Pending(*current));
        }
        let deadline_unix_ms = self
            .clock
            .now_unix_ms()
            .saturating_add(u64::from(delay_s) * 1000);
        let requested = Pending {
            action,
            deadline_unix_ms,
        };
        *pending = Some(requested);
        self.shared.changed.notify_all();
        Ok(requested)
    }

    /// Stop the countdown. `false` means nothing was counting down, or the
    /// pending action is already being performed and can no longer be stopped.
    pub fn cancel(&self) -> bool {
        let mut pending = self.lock();
        if self.shared.firing.load(Ordering::SeqCst) {
            return false;
        }
        let cancelled = pending.take().is_some();
        if cancelled {
            self.shared.changed.notify_all();
        }
        cancelled
    }

    pub fn pending(&self) -> Option<Pending> {
        self.lock().to_owned()
    }

    /// Ask the backend for an idle-sleep lock, held while the value lives.
    pub fn inhibit_idle_sleep(&self, why: &str) -> Result<IdleInhibitor> {
        self.backend.inhibit_idle_sleep(why)
    }

    /// Fire the pending action if its deadline has passed, and say which one
    /// fired. The runner calls this every time it wakes; tests call it after
    /// moving a fake clock, so the countdown's real path is exercised without
    /// waiting.
    ///
    /// The action stays pending until its transition has ended. Acceptance by
    /// the backend is not enough, because the backend may delay the action.
    /// While it is pending, [`PowerController::pending`] reports it, so run
    /// admission that checks `pending` is refused for the whole transition. The
    /// lock is released while waiting, so `pending`, `cancel` and `request`
    /// never block on it; `cancel` and `request` refuse instead.
    pub fn fire_due(&self) -> Option<PowerActionKind> {
        let pending = self.lock();
        if self.shared.stopped.load(Ordering::SeqCst) || self.shared.firing.load(Ordering::SeqCst) {
            return None;
        }
        let now = self.clock.now_unix_ms();
        let requested = pending
            .as_ref()
            .filter(|entry| entry.deadline_unix_ms <= now)
            .copied()?;
        self.shared.firing.store(true, Ordering::SeqCst);
        drop(pending);
        let end = match self.backend.perform(requested.action) {
            Ok(transition) => transition.wait(&self.shared.stopped),
            Err(error) => TransitionEnd::Failed(error.to_string()),
        };
        if let TransitionEnd::Failed(reason) = &end {
            eprintln!(
                "barged: {} did not happen: {reason}",
                requested.action.as_str()
            );
        }
        // Every ending clears the action, so admission reopens. A restart or
        // shutdown that does take effect ends the process before it matters.
        let mut pending = self.lock();
        *pending = None;
        self.shared.firing.store(false, Ordering::SeqCst);
        self.shared.changed.notify_all();
        Some(requested.action)
    }

    /// Start the countdown thread. It ends when [`PowerController::stop`] is
    /// called.
    pub fn start(&self) -> std::io::Result<JoinHandle<()>> {
        let runner = self.clone();
        std::thread::Builder::new()
            .name("barged-countdown".to_string())
            .spawn(move || runner.run())
    }

    /// Ask the countdown thread to finish. A pending action is dropped, not
    /// fired: a daemon being stopped must not power off the machine.
    pub fn stop(&self) {
        let _pending = self.lock();
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.changed.notify_all();
    }

    fn run(&self) {
        while !self.shared.stopped.load(Ordering::SeqCst) {
            self.wait_for_change();
            if !self.shared.stopped.load(Ordering::SeqCst) {
                self.fire_due();
            }
        }
    }

    fn wait_for_change(&self) {
        let pending = self.lock();
        if self.shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        // A transition that is holding admission closed waits for its own end,
        // not for a deadline that has already passed, so it must not spin.
        match pending.as_ref() {
            Some(entry) if !self.shared.firing.load(Ordering::SeqCst) => {
                let wait = Duration::from_millis(
                    entry
                        .deadline_unix_ms
                        .saturating_sub(self.clock.now_unix_ms()),
                );
                drop(self.shared.changed.wait_timeout(pending, wait));
            }
            _ => {
                drop(self.shared.changed.wait(pending));
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Pending>> {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Logind's notices, counted for each kind of action. One subscription per
/// signal is made the first time a power action is attempted, before any call is
/// sent, and lives for the rest of the process. Nothing is set up per action, so a
/// refused call leaves nothing behind.
#[cfg(target_os = "linux")]
struct Notices {
    sleep: Mutex<Counts>,
    shutdown: Mutex<Counts>,
    /// Set if a subscription ends. A daemon whose notices have stopped cannot
    /// tell when an action ends, so it refuses power actions.
    lost: AtomicBool,
    /// Keeps the bus connection the subscriptions use open.
    connection: zbus::blocking::Connection,
}

#[cfg(target_os = "linux")]
impl Notices {
    fn slot(&self, action: PowerActionKind) -> &Mutex<Counts> {
        match action {
            PowerActionKind::Sleep => &self.sleep,
            PowerActionKind::Restart | PowerActionKind::Shutdown => &self.shutdown,
        }
    }

    fn counts(&self, action: PowerActionKind) -> Counts {
        *self
            .slot(action)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, action: PowerActionKind, starting: bool) {
        let mut counts = self
            .slot(action)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if starting {
            counts.starts += 1;
        } else {
            counts.ends += 1;
        }
    }
}

#[cfg(target_os = "linux")]
static NOTICES: OnceLock<std::result::Result<Arc<Notices>, String>> = OnceLock::new();

/// The notices, subscribing on first use. A failed subscription is remembered,
/// so every later power action is refused with the same reason.
#[cfg(target_os = "linux")]
fn notices() -> std::result::Result<Arc<Notices>, String> {
    NOTICES
        .get_or_init(|| subscribe().map_err(|error| error.to_string()))
        .clone()
}

#[cfg(target_os = "linux")]
fn subscribe() -> Result<Arc<Notices>> {
    let connection = zbus::blocking::Connection::system()
        .map_err(|error| Error::new(format!("cannot reach the system D-Bus: {error}")))?;
    let proxy = zbus::blocking::Proxy::new_owned(
        connection.clone(),
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .map_err(|error| Error::new(format!("cannot reach logind's manager: {error}")))?;
    let notices = Arc::new(Notices {
        sleep: Mutex::new(Counts::default()),
        shutdown: Mutex::new(Counts::default()),
        lost: AtomicBool::new(false),
        connection,
    });
    for (signal, action) in [
        ("PrepareForSleep", PowerActionKind::Sleep),
        ("PrepareForShutdown", PowerActionKind::Shutdown),
    ] {
        let signals = proxy
            .receive_signal(signal)
            .map_err(|error| Error::new(format!("cannot watch logind's {signal}: {error}")))?;
        let watcher = Arc::clone(&notices);
        std::thread::Builder::new()
            .name(format!("barged-{signal}"))
            .spawn(move || {
                for message in signals {
                    if let Ok(starting) = message.body().deserialize::<bool>() {
                        watcher.record(action, starting);
                    }
                }
                watcher.lost.store(true, Ordering::SeqCst);
                eprintln!(
                    "barged: the logind {signal} notices have stopped; power actions are refused"
                );
            })
            .map_err(|error| {
                Error::new(format!("cannot start the logind {signal} watch: {error}"))
            })?;
    }
    Ok(notices)
}

/// An accepted logind action, followed through the notices counted since before
/// its call.
#[cfg(target_os = "linux")]
struct LogindTransition {
    action: PowerActionKind,
    base: Counts,
    notices: Arc<Notices>,
}

#[cfg(target_os = "linux")]
impl PowerTransition for LogindTransition {
    fn wait(self: Box<Self>, stopping: &AtomicBool) -> TransitionEnd {
        let mut counts = || {
            if self.notices.lost.load(Ordering::SeqCst) {
                Err("the logind notices have stopped".to_string())
            } else {
                Ok(self.notices.counts(self.action))
            }
        };
        settle(
            self.action,
            self.base,
            &mut counts,
            stopping,
            START_TIMEOUT,
            POLL_INTERVAL,
        )
    }
}

/// Linux's power backend: logind over the system bus.
#[cfg(target_os = "linux")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Logind;

#[cfg(target_os = "linux")]
impl PowerBackend for Logind {
    fn perform(&self, action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
        let notices = notices().map_err(|reason| {
            Error::new(format!(
                "cannot follow logind for {}: {reason}",
                action.as_str()
            ))
        })?;
        if notices.lost.load(Ordering::SeqCst) {
            return Err(Error::new(format!(
                "cannot follow logind for {}: its notices have stopped",
                action.as_str()
            )));
        }
        // Count from before the call, so a notice that the call causes is this
        // action's, however quickly it arrives.
        let base = notices.counts(action);
        let method = logind_method(action);
        notices
            .connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                method,
                // `interactive = false`: the polkit rule grants exactly these
                // three actions to the daemon's user, so no prompt is possible.
                &(false,),
            )
            .map_err(|error| {
                Error::new(format!(
                    "logind refused {method} for {}: {error}",
                    action.as_str()
                ))
            })?;
        Ok(Box::new(LogindTransition {
            action,
            base,
            notices,
        }))
    }

    fn inhibit_idle_sleep(&self, why: &str) -> Result<IdleInhibitor> {
        let connection = zbus::blocking::Connection::system()
            .map_err(|error| Error::new(format!("cannot reach the system D-Bus: {error}")))?;
        let reply = connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &("sleep:idle", "barged", why, "block"),
            )
            .map_err(|error| Error::new(format!("logind refused an idle-sleep lock: {error}")))?;
        // The reply carries the lock as a file descriptor. Keeping it open keeps
        // the lock; closing it is how logind learns the run is over.
        let lock: zbus::zvariant::OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|error| Error::new(format!("logind sent no lock descriptor: {error}")))?;
        Ok(IdleInhibitor::new(lock))
    }
}

/// Every non-Linux build: state works, power does not.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

#[cfg(not(target_os = "linux"))]
impl PowerBackend for Unavailable {
    fn perform(&self, action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
        Err(Error::new(format!(
            "this build has no power backend for {}; {} needs Linux and logind",
            std::env::consts::OS,
            action.as_str()
        )))
    }

    fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
        Err(Error::new(format!(
            "this build has no sleep lock on {}; runs cannot keep the machine awake",
            std::env::consts::OS
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn stop_before_runner_wait_does_not_fire_due_action() {
        let (controller, backend, _) = controller();
        controller.request(PowerActionKind::Shutdown, 0).unwrap();
        controller.stop();
        controller.run();
        assert_eq!(controller.fire_due(), None);
        assert!(backend.called().is_empty());
    }

    #[test]
    fn stop_synchronizes_with_the_wait_mutex() {
        let (controller, backend, _) = controller();
        controller.request(PowerActionKind::Shutdown, 0).unwrap();
        let guard = controller.lock();
        let (started, received) = std::sync::mpsc::channel();
        let (finished, completion) = std::sync::mpsc::channel();
        let stop = controller.clone();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            stop.stop();
            finished.send(()).unwrap();
        });
        received.recv().unwrap();
        let while_locked = completion.recv_timeout(Duration::from_millis(200));
        drop(guard);
        thread.join().unwrap();
        assert_eq!(
            while_locked,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
        completion.recv_timeout(Duration::from_secs(1)).unwrap();
        controller.wait_for_change();
        assert_eq!(controller.fire_due(), None);
        assert!(backend.called().is_empty());
    }

    /// Accepts every action, and reports the same end for each one.
    #[derive(Debug)]
    struct Scripted(TransitionEnd);

    impl PowerBackend for Scripted {
        fn perform(&self, _: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            Ok(Box::new(Ended(self.0.clone())))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("this fake takes no sleep lock"))
        }
    }

    #[derive(Debug)]
    struct Ended(TransitionEnd);

    impl PowerTransition for Ended {
        fn wait(self: Box<Self>, _stopping: &AtomicBool) -> TransitionEnd {
            self.0
        }
    }

    /// Refuses every call.
    #[derive(Debug)]
    struct Refusing;

    impl PowerBackend for Refusing {
        fn perform(&self, _: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            Err(Error::new("logind refused the call"))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("this fake takes no sleep lock"))
        }
    }

    #[test]
    fn a_refused_call_reopens_admission() {
        let controller = PowerController::new(Arc::new(Refusing), Arc::new(SystemClock));
        controller.request(PowerActionKind::Shutdown, 0).unwrap();
        assert_eq!(controller.fire_due(), Some(PowerActionKind::Shutdown));
        assert_eq!(controller.pending(), None);
        assert!(controller.request(PowerActionKind::Sleep, 0).is_ok());
    }

    #[test]
    fn a_failed_transition_reopens_admission() {
        let controller = PowerController::new(
            Arc::new(Scripted(TransitionEnd::Failed("not started".to_string()))),
            Arc::new(SystemClock),
        );
        controller.request(PowerActionKind::Sleep, 0).unwrap();
        assert_eq!(controller.fire_due(), Some(PowerActionKind::Sleep));
        assert_eq!(controller.pending(), None);
        assert!(controller.request(PowerActionKind::Sleep, 0).is_ok());
    }

    /// Reads `counts` in turn, then keeps reading the last one.
    fn scripted_counts(
        counts: &[Counts],
    ) -> impl FnMut() -> std::result::Result<Counts, String> + '_ {
        let mut next = 0;
        move || {
            let value = counts[next.min(counts.len() - 1)];
            next += 1;
            Ok(value)
        }
    }

    fn settle_script(
        action: PowerActionKind,
        base: Counts,
        counts: &[Counts],
        stopping: bool,
        start_timeout: Duration,
    ) -> TransitionEnd {
        let flag = AtomicBool::new(stopping);
        let mut read = scripted_counts(counts);
        settle(
            action,
            base,
            &mut read,
            &flag,
            start_timeout,
            Duration::from_millis(1),
        )
    }

    #[test]
    fn a_transition_that_begins_and_ends_before_the_first_check_completes() {
        // A sleep freezes the daemon, so both notices can arrive before any check.
        let end = settle_script(
            PowerActionKind::Sleep,
            Counts::default(),
            &[Counts { starts: 1, ends: 1 }],
            false,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Completed);
    }

    #[test]
    fn a_sleep_completes_after_a_delayed_start() {
        let end = settle_script(
            PowerActionKind::Sleep,
            Counts::default(),
            &[
                Counts::default(),
                Counts::default(),
                Counts { starts: 1, ends: 0 },
                Counts { starts: 1, ends: 1 },
            ],
            false,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Completed);
    }

    #[test]
    fn a_shutdown_that_starts_and_ends_while_the_daemon_lives_fails() {
        // logind raises the start, then ends the job without stopping the daemon.
        let end = settle_script(
            PowerActionKind::Shutdown,
            Counts::default(),
            &[
                Counts::default(),
                Counts { starts: 1, ends: 0 },
                Counts { starts: 1, ends: 1 },
            ],
            false,
            Duration::from_secs(5),
        );
        assert!(
            matches!(&end, TransitionEnd::Failed(reason) if reason.contains("without stopping")),
            "{end:?}"
        );
    }

    #[test]
    fn a_restart_that_begins_and_ends_before_the_first_check_fails() {
        let end = settle_script(
            PowerActionKind::Restart,
            Counts::default(),
            &[Counts { starts: 1, ends: 1 }],
            false,
            Duration::from_secs(5),
        );
        assert!(matches!(end, TransitionEnd::Failed(_)), "{end:?}");
    }

    #[test]
    fn notices_from_before_the_call_do_not_count_as_this_action() {
        // The base already includes an earlier sleep, so nothing new has happened.
        let base = Counts { starts: 1, ends: 1 };
        let end = settle_script(
            PowerActionKind::Sleep,
            base,
            &[base],
            false,
            Duration::from_millis(20),
        );
        assert!(
            matches!(&end, TransitionEnd::Failed(reason) if reason.contains("within")),
            "{end:?}"
        );
    }

    #[test]
    fn an_action_that_never_starts_times_out_and_reopens() {
        let end = settle_script(
            PowerActionKind::Restart,
            Counts::default(),
            &[Counts::default()],
            false,
            Duration::from_millis(20),
        );
        assert!(
            matches!(&end, TransitionEnd::Failed(reason) if reason.contains("within")),
            "{end:?}"
        );
    }

    #[test]
    fn an_unreadable_state_fails_the_transition() {
        let flag = AtomicBool::new(false);
        let mut read = || Err("the notices have stopped".to_string());
        let end = settle(
            PowerActionKind::Sleep,
            Counts::default(),
            &mut read,
            &flag,
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert!(matches!(end, TransitionEnd::Failed(_)), "{end:?}");
    }

    #[test]
    fn stopping_interrupts_a_transition_at_once() {
        let end = settle_script(
            PowerActionKind::Sleep,
            Counts::default(),
            &[Counts { starts: 1, ends: 0 }],
            true,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Interrupted);
    }

    /// Accepts every action, and announces it so a test can see the transition
    /// is open.
    #[derive(Debug)]
    struct Unresolved(Mutex<std::sync::mpsc::Sender<()>>);

    impl PowerBackend for Unresolved {
        fn perform(&self, _: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            self.0.lock().unwrap().send(()).unwrap();
            Ok(Box::new(Stuck))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("this fake takes no sleep lock"))
        }
    }

    /// A sleep that starts and never resumes.
    #[derive(Debug)]
    struct Stuck;

    impl PowerTransition for Stuck {
        fn wait(self: Box<Self>, stopping: &AtomicBool) -> TransitionEnd {
            let mut counts =
                || -> std::result::Result<Counts, String> { Ok(Counts { starts: 1, ends: 0 }) };
            settle(
                PowerActionKind::Sleep,
                Counts::default(),
                &mut counts,
                stopping,
                Duration::from_secs(60),
                Duration::from_millis(1),
            )
        }
    }

    #[test]
    fn stopping_wakes_a_transition_that_never_resolves() {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let controller = PowerController::new(
            Arc::new(Unresolved(Mutex::new(entered_tx))),
            Arc::new(SystemClock),
        );
        controller.request(PowerActionKind::Sleep, 0).unwrap();
        let runner = controller.start().unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the transition begins");
        controller.stop();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            runner.join().unwrap();
            let _ = done.send(());
        });
        finished
            .recv_timeout(Duration::from_secs(5))
            .expect("stop ends the wait and the runner exits");
    }

    #[derive(Debug, Default)]
    struct RecordingBackend(Mutex<Vec<PowerActionKind>>);

    impl PowerBackend for RecordingBackend {
        fn perform(&self, action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            self.0.lock().unwrap().push(action);
            Ok(Box::new(Settled))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("this fake takes no sleep lock"))
        }
    }

    impl RecordingBackend {
        fn called(&self) -> Vec<PowerActionKind> {
            self.0.lock().unwrap().clone()
        }
    }

    #[derive(Debug, Default)]
    struct FakeClock(Mutex<u64>);

    impl FakeClock {
        fn at(&self, millis: u64) {
            *self.0.lock().unwrap() = millis;
        }
        fn advance(&self, millis: u64) {
            *self.0.lock().unwrap() += millis;
        }
    }

    impl Clock for FakeClock {
        fn now_unix_ms(&self) -> u64 {
            *self.0.lock().unwrap()
        }
    }

    fn controller() -> (PowerController, Arc<RecordingBackend>, Arc<FakeClock>) {
        let backend = Arc::new(RecordingBackend::default());
        let clock = Arc::new(FakeClock::default());
        clock.at(1_000);
        let performer: Arc<dyn PowerBackend> = backend.clone();
        let time: Arc<dyn Clock> = clock.clone();
        (PowerController::new(performer, time), backend, clock)
    }

    #[test]
    fn backend_does_not_hold_pending_lock() {
        struct Blocking(
            std::sync::mpsc::Sender<()>,
            Mutex<std::sync::mpsc::Receiver<()>>,
        );
        impl PowerBackend for Blocking {
            fn perform(&self, _: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
                self.0.send(()).unwrap();
                self.1.lock().unwrap().recv().unwrap();
                Ok(Box::new(Settled))
            }

            fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
                Err(Error::new("this fake takes no sleep lock"))
            }
        }
        let (entered, wait) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let controller = PowerController::new(
            Arc::new(Blocking(entered, Mutex::new(resume))),
            Arc::new(SystemClock),
        );
        controller.request(PowerActionKind::Shutdown, 0).unwrap();
        let worker = controller.clone();
        let thread = std::thread::spawn(move || worker.fire_due());
        wait.recv().unwrap();
        let check = controller.clone();
        let (done, result) = std::sync::mpsc::channel();
        let probe = std::thread::spawn(move || {
            let pending = check.pending();
            let cancelled = check.cancel();
            let refused = check.request(PowerActionKind::Sleep, 0).is_err();
            done.send((pending, cancelled, refused)).unwrap();
        });
        // The probe finishes while the backend call is still blocked, so the
        // call neither holds the lock nor lets the action go unnoticed.
        let observed = result.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        thread.join().unwrap();
        probe.join().unwrap();
        let (pending, cancelled, refused) = observed.unwrap();
        assert_eq!(
            pending.map(|entry| entry.action),
            Some(PowerActionKind::Shutdown)
        );
        assert!(!cancelled, "a firing action cannot be cancelled");
        assert!(refused, "a firing action still blocks a new request");
        assert_eq!(controller.pending(), None, "cleared once the call returns");
    }

    #[test]
    fn a_countdown_fires_once_when_its_deadline_passes() {
        let (controller, backend, clock) = controller();
        let pending = controller.request(PowerActionKind::Sleep, 15).unwrap();
        assert_eq!(pending.deadline_unix_ms, 16_000);
        assert_eq!(controller.pending(), Some(pending));
        assert_eq!(controller.fire_due(), None);
        assert!(backend.called().is_empty());

        clock.advance(15_000);
        assert_eq!(controller.fire_due(), Some(PowerActionKind::Sleep));
        assert_eq!(backend.called(), vec![PowerActionKind::Sleep]);
        assert_eq!(controller.pending(), None);
        // Firing is once: the deadline is gone with the action.
        assert_eq!(controller.fire_due(), None);
        assert_eq!(backend.called(), vec![PowerActionKind::Sleep]);
    }

    #[test]
    fn cancel_before_the_deadline_means_the_backend_is_never_called() {
        let (controller, backend, clock) = controller();
        controller.request(PowerActionKind::Restart, 60).unwrap();
        clock.advance(59_000);
        assert!(controller.cancel());
        assert_eq!(controller.pending(), None);
        clock.advance(60_000);
        assert_eq!(controller.fire_due(), None);
        assert!(backend.called().is_empty());
        assert!(!controller.cancel(), "nothing left to cancel");
    }

    #[test]
    fn a_second_action_is_refused_while_one_is_pending() {
        let (controller, backend, clock) = controller();
        let first = controller.request(PowerActionKind::Sleep, 15).unwrap();
        assert_eq!(
            controller.request(PowerActionKind::Shutdown, 15),
            Err(RequestError::Pending(first))
        );
        clock.advance(15_000);
        controller.fire_due();
        assert_eq!(backend.called(), vec![PowerActionKind::Sleep]);
        // Once it fired, a new action is accepted.
        controller.request(PowerActionKind::Shutdown, 15).unwrap();
    }

    #[test]
    fn delays_are_bounded_and_zero_is_immediate() {
        let (controller, backend, clock) = controller();
        assert_eq!(
            controller.request(PowerActionKind::Sleep, MAX_POWER_DELAY_S + 1),
            Err(RequestError::DelayTooLong {
                limit: MAX_POWER_DELAY_S
            })
        );
        // Zero means the countdown is already over: the next wake fires it.
        let immediate = controller.request(PowerActionKind::Shutdown, 0).unwrap();
        assert_eq!(immediate.deadline_unix_ms, clock.now_unix_ms());
        assert_eq!(controller.fire_due(), Some(PowerActionKind::Shutdown));
        assert_eq!(backend.called(), vec![PowerActionKind::Shutdown]);
    }

    #[test]
    fn only_the_three_actions_have_a_logind_method() {
        let methods: Vec<&str> = [
            PowerActionKind::Sleep,
            PowerActionKind::Restart,
            PowerActionKind::Shutdown,
        ]
        .into_iter()
        .map(logind_method)
        .collect();
        assert_eq!(methods, vec!["Suspend", "Reboot", "PowerOff"]);
    }

    #[test]
    fn the_runner_fires_a_short_countdown_on_a_real_clock() {
        let backend = Arc::new(RecordingBackend::default());
        let performer: Arc<dyn PowerBackend> = backend.clone();
        let controller = PowerController::new(performer, Arc::new(SystemClock));

        controller.request(PowerActionKind::Sleep, 0).unwrap();
        let runner = controller.start().unwrap();
        let mut fired = Vec::new();
        for _ in 0..200 {
            fired = backend.called();
            if !fired.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        controller.stop();
        runner.join().unwrap();
        assert_eq!(fired, vec![PowerActionKind::Sleep]);
        assert_eq!(controller.pending(), None);
    }

    #[test]
    fn stopping_drops_a_pending_action_instead_of_firing_it() {
        let (controller, backend, _clock) = controller();
        controller.request(PowerActionKind::Shutdown, 15).unwrap();
        let runner = controller.start().unwrap();
        controller.stop();
        runner.join().unwrap();
        assert_eq!(
            controller.pending(),
            Some(Pending {
                action: PowerActionKind::Shutdown,
                deadline_unix_ms: 16_000,
            })
        );
        assert!(backend.called().is_empty());
    }
}
