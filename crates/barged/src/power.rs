//! Power: one pending action, a deadline, and a backend that performs exactly
//! three things.
//!
//! [`PowerBackend`] is the seam. On Linux the implementation asks logind over
//! D-Bus for `Suspend`, `Reboot` or `PowerOff`; it never runs a command and the
//! request body cannot name a method, because [`PowerActionKind`] is a closed
//! enum. [`Clock`] is the other seam: tests advance a fake clock instead of
//! sleeping.

use std::fmt;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use barge::run::UserActivitySource;
use barge_machine::{Pending, PowerActionKind, MAX_POWER_DELAY_S};

use crate::runs::RunWait;
use crate::{Error, Result};

/// A user-activity reading and the evidence used to classify it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserActivity {
    /// Whether a seated graphical user is active, when known.
    pub user_active: Option<bool>,
    /// Evidence source for the reading.
    pub source: UserActivitySource,
}

impl UserActivity {
    pub(crate) fn unknown() -> Self {
        Self::default()
    }
}

/// What the daemon performs when a countdown fires, and the idle-sleep lock it
/// can hold while a run is active.
pub trait PowerBackend: Send + Sync + 'static {
    /// Whether this build can perform power actions at all. A build that
    /// cannot refuses requests up front instead of counting down to a failure.
    fn supported(&self) -> bool {
        true
    }

    /// Ask for `action`. Returns once the backend has accepted it, with the
    /// transition to wait on. Acceptance is not the end: a backend may delay the
    /// action, so the transition is what says when it has happened.
    fn perform(&self, action: PowerActionKind) -> Result<Box<dyn PowerTransition>>;

    /// Take a `sleep:idle` block inhibitor. It stops automatic idle suspend for
    /// as long as the returned value lives. Explicit power actions are refused by
    /// the daemon itself while a run is active, so they never rely on this lock.
    fn inhibit_idle_sleep(&self, why: &str) -> Result<IdleInhibitor>;

    /// Whether another application holds a blocking `sleep` or `idle` inhibitor,
    /// which keeps the machine awake in its own right. `None` when this build
    /// cannot ask (no logind); an error when it could not be read, which the
    /// idle hand-back treats as inhibited. barged's own `barged` locks and
    /// `delay`-mode inhibitors never count (docs/knowledge/machines.md,
    /// "Keeping awake").
    fn foreign_sleep_block(&self) -> Option<Result<bool>> {
        None
    }

    /// Whether a seated graphical session is active, unlocked and not idle.
    /// Returns `None` when session state cannot be determined (non-Linux or
    /// unreachable logind).
    fn user_active(&self) -> Option<bool> {
        None
    }

    /// User activity with the source used to classify it. Backends that only
    /// implement the older `user_active` hook are treated as logind sources.
    fn user_activity(&self) -> UserActivity {
        let user_active = self.user_active();
        UserActivity {
            user_active,
            source: if user_active.is_some() {
                UserActivitySource::Logind
            } else {
                UserActivitySource::Unknown
            },
        }
    }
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

/// One notice, in the order the daemon's single bus stream delivered it. logind's
/// notices and the daemon's own barrier share that stream, so their order is the
/// order the bus sent them in.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notice {
    /// logind's start (`true`) or end (`false`) for a sleep, restart or shutdown.
    Logind {
        action: PowerActionKind,
        starting: bool,
    },
    /// The daemon's own marker, sent just before a power call.
    Barrier(u64),
}

/// The position just after the barrier `serial`, once it has arrived. Every notice
/// before that position arrived before the call was made, so none of them is the
/// call's.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn boundary(log: &[Notice], serial: u64) -> Option<usize> {
    log.iter()
        .position(|notice| *notice == Notice::Barrier(serial))
        .map(|index| index + 1)
}

/// The logind notices for one kind of action from `base` on, in arrival order.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn notices_since(log: &[Notice], base: usize, action: PowerActionKind) -> Vec<bool> {
    let kind = signal_kind(action);
    log.get(base..)
        .unwrap_or(&[])
        .iter()
        .filter_map(|notice| match notice {
            Notice::Logind {
                action: seen,
                starting,
            } if signal_kind(*seen) == kind => Some(*starting),
            _ => None,
        })
        .collect()
}

/// Restart and shutdown share logind's `PrepareForShutdown` notice.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn signal_kind(action: PowerActionKind) -> PowerActionKind {
    match action {
        PowerActionKind::Sleep => PowerActionKind::Sleep,
        PowerActionKind::Restart | PowerActionKind::Shutdown => PowerActionKind::Shutdown,
        PowerActionKind::Unknown => PowerActionKind::Unknown,
    }
}

/// Pairs logind's notices for one transition, in arrival order. A start opens
/// the transition, and the end that closes it comes after. An end with nothing
/// open belongs to an earlier transition, so it is skipped: it cannot settle
/// this one, even when this one's start has already arrived.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn ended(seen: &[bool]) -> bool {
    let mut open = 0_u32;
    for &starting in seen {
        if starting {
            open += 1;
        } else if open > 0 {
            open -= 1;
            if open == 0 {
                return true;
            }
        }
    }
    false
}

/// Follow an accepted action through logind's notices. `since` returns every
/// notice for this kind of action from the point the call was made, in arrival
/// order, so a notice that arrived before the first check is still seen.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn settle(
    action: PowerActionKind,
    since: &mut dyn FnMut() -> std::result::Result<Vec<bool>, String>,
    stopping: &AtomicBool,
    start_timeout: Duration,
    poll: Duration,
) -> TransitionEnd {
    let deadline = Instant::now() + start_timeout;
    loop {
        if stopping.load(Ordering::SeqCst) {
            return TransitionEnd::Interrupted;
        }
        let seen = match since() {
            Ok(seen) => seen,
            Err(reason) => {
                return TransitionEnd::Failed(format!(
                    "cannot follow logind's notices for the {}: {reason}",
                    action.as_str()
                ));
            }
        };
        if ended(&seen) {
            return match action {
                PowerActionKind::Sleep => TransitionEnd::Completed,
                PowerActionKind::Restart | PowerActionKind::Shutdown => {
                    TransitionEnd::Failed(format!(
                        "logind ended the {} without stopping the daemon",
                        action.as_str()
                    ))
                }
                PowerActionKind::Unknown => {
                    TransitionEnd::Failed("logind ended an unknown power action".to_string())
                }
            };
        }
        if !seen.iter().any(|&starting| starting) && Instant::now() >= deadline {
            return TransitionEnd::Failed(format!(
                "logind did not start the {} within {}s",
                action.as_str(),
                start_timeout.as_secs()
            ));
        }
        std::thread::sleep(poll);
    }
}

/// The live subscription in `slot`, making one if the slot is empty or the last
/// one was lost. A failed attempt leaves the slot empty, so the next request
/// tries again instead of inheriting the failure.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn live_or_subscribe<T>(
    slot: &mut Option<Arc<T>>,
    is_lost: impl Fn(&T) -> bool,
    subscribe: impl FnOnce() -> Result<Arc<T>>,
) -> Result<Arc<T>> {
    if let Some(live) = slot.as_ref() {
        if !is_lost(live) {
            return Ok(Arc::clone(live));
        }
    }
    let fresh = subscribe()?;
    *slot = Some(Arc::clone(&fresh));
    Ok(fresh)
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

/// Time source for daemon timestamps and run budgets.
pub trait Clock: Send + Sync + 'static {
    fn now_unix_ms(&self) -> u64;

    /// Monotonic time for elapsed run budgets, independent of wall time.
    fn now_monotonic(&self) -> Instant {
        Instant::now()
    }

    /// Whether to keep the transport's real-time watchdog as a budget backstop.
    /// A manual run clock owns expiry itself.
    fn uses_realtime_run_watchdog(&self) -> bool {
        true
    }

    /// Back off before polling a run dependency again.
    fn wait_for_run(&self, _wait: RunWait, delay: Duration) {
        std::thread::sleep(delay);
    }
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
    /// The daemon does not recognize the requested power action.
    UnknownAction,
    /// One action is already counting down.
    Pending(Pending),
    /// The delay is longer than the daemon accepts.
    DelayTooLong { limit: u32 },
    /// This build has no power backend (for example, macOS).
    Unsupported,
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAction => write!(f, "unknown power action"),
            Self::Pending(pending) => write!(
                f,
                "a {} is already pending until {}",
                pending.action.as_str(),
                pending.deadline_unix_ms
            ),
            Self::DelayTooLong { limit } => {
                write!(f, "delay must be 0-{limit} seconds")
            }
            Self::Unsupported => write!(
                f,
                "this build has no power backend for {}; power needs Linux and logind",
                std::env::consts::OS
            ),
        }
    }
}

/// The logind method for a supported action; unknown actions have no method.
pub fn logind_method(action: PowerActionKind) -> Option<&'static str> {
    match action {
        PowerActionKind::Sleep => Some("Suspend"),
        PowerActionKind::Restart => Some("Reboot"),
        PowerActionKind::Shutdown => Some("PowerOff"),
        PowerActionKind::Unknown => None,
    }
}

/// Who asked for a countdown. New work may take the machine back from the idle
/// hand-back but never from an explicit request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingOwner {
    /// A caller's explicit power request.
    Requested,
    /// The idle hand-back's own sleep countdown.
    IdleHandback,
}

/// The last check before a hand-back countdown performs its action. `Err` is
/// the reason to withdraw it.
pub(crate) type LastCheck = Arc<dyn Fn() -> std::result::Result<(), String> + Send + Sync>;

/// One countdown, with who owns it and the check that runs immediately before
/// its action.
#[derive(Clone)]
struct PendingEntry {
    pending: Pending,
    owner: PendingOwner,
    last_check: Option<LastCheck>,
}

impl fmt::Debug for PendingEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingEntry")
            .field("pending", &self.pending)
            .field("owner", &self.owner)
            .field("has_last_check", &self.last_check.is_some())
            .finish()
    }
}

#[derive(Debug)]
struct Shared {
    pending: Mutex<Option<PendingEntry>>,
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

    /// Whether this build's backend can perform power actions.
    pub fn supported(&self) -> bool {
        self.backend.supported()
    }

    /// Accept a countdown, or refuse because one is already running.
    pub fn request(
        &self,
        action: PowerActionKind,
        delay_s: u32,
    ) -> std::result::Result<Pending, RequestError> {
        self.request_entry(action, delay_s, PendingOwner::Requested, None)
    }

    /// Accept the idle hand-back's countdown. `last_check` runs immediately
    /// before the action is performed, so a condition that changed after the
    /// hand-back's last sample still withdraws it before logind is asked.
    pub(crate) fn request_handback(
        &self,
        action: PowerActionKind,
        delay_s: u32,
        last_check: LastCheck,
    ) -> std::result::Result<Pending, RequestError> {
        self.request_entry(
            action,
            delay_s,
            PendingOwner::IdleHandback,
            Some(last_check),
        )
    }

    fn request_entry(
        &self,
        action: PowerActionKind,
        delay_s: u32,
        owner: PendingOwner,
        last_check: Option<LastCheck>,
    ) -> std::result::Result<Pending, RequestError> {
        if action == PowerActionKind::Unknown {
            return Err(RequestError::UnknownAction);
        }
        if !self.supported() {
            return Err(RequestError::Unsupported);
        }
        if delay_s > MAX_POWER_DELAY_S {
            return Err(RequestError::DelayTooLong {
                limit: MAX_POWER_DELAY_S,
            });
        }
        let mut pending = self.lock();
        if let Some(current) = pending.as_ref() {
            return Err(RequestError::Pending(current.pending));
        }
        let deadline_unix_ms = self
            .clock
            .now_unix_ms()
            .saturating_add(u64::from(delay_s) * 1000);
        let requested = Pending {
            action,
            deadline_unix_ms,
        };
        *pending = Some(PendingEntry {
            pending: requested,
            owner,
            last_check,
        });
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

    /// Stop `expected` if it is still the pending action, leaving any other
    /// countdown alone. `false` means it already fired, was cancelled, or was
    /// replaced, so the caller must not assume it can still be stopped.
    pub fn cancel_if(&self, expected: Pending) -> bool {
        let mut pending = self.lock();
        let matches = pending
            .as_ref()
            .is_some_and(|entry| entry.pending == expected);
        if self.shared.firing.load(Ordering::SeqCst) || !matches {
            return false;
        }
        *pending = None;
        self.shared.changed.notify_all();
        true
    }

    /// Withdraw a countdown the idle hand-back owns, so new work can be
    /// admitted at once. `false` when nothing is pending, a caller owns it, or
    /// its action is already being performed.
    pub(crate) fn cancel_handback(&self) -> bool {
        let mut pending = self.lock();
        if self.shared.firing.load(Ordering::SeqCst) {
            return false;
        }
        let handback = pending
            .as_ref()
            .is_some_and(|entry| entry.owner == PendingOwner::IdleHandback);
        if handback {
            *pending = None;
            self.shared.changed.notify_all();
        }
        handback
    }

    pub fn pending(&self) -> Option<Pending> {
        self.lock().as_ref().map(|entry| entry.pending)
    }

    /// Ask the backend for an idle-sleep lock, held while the value lives.
    pub fn inhibit_idle_sleep(&self, why: &str) -> Result<IdleInhibitor> {
        self.backend.inhibit_idle_sleep(why)
    }

    /// Whether another application holds a blocking sleep or idle inhibitor.
    /// See [`PowerBackend::foreign_sleep_block`].
    pub fn foreign_sleep_block(&self) -> Option<Result<bool>> {
        self.backend.foreign_sleep_block()
    }

    /// Whether a seated graphical session is active, unlocked and not idle.
    pub fn user_active(&self) -> Option<bool> {
        self.backend.user_activity().user_active
    }

    /// Whether a seated graphical user is active, including its evidence source.
    pub fn user_activity(&self) -> UserActivity {
        self.backend.user_activity()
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
        let due = pending
            .as_ref()
            .filter(|entry| entry.pending.deadline_unix_ms <= now)
            .cloned()?;
        drop(pending);

        // A hand-back countdown validates once more here, with no lock held, so
        // a condition that changed after its last sample still withdraws it
        // before the backend is asked.
        if let Some(last_check) = due.last_check.clone() {
            if let Err(reason) = last_check() {
                self.withdraw(due.pending, &reason);
                return None;
            }
        }
        self.perform_if_still_due(due.pending)
    }

    /// Clear `expected` if it is still pending, and say why it was withdrawn.
    fn withdraw(&self, expected: Pending, reason: &str) {
        let mut pending = self.lock();
        let matches = pending
            .as_ref()
            .is_some_and(|entry| entry.pending == expected);
        if matches {
            *pending = None;
            self.shared.changed.notify_all();
            eprintln!("barged: {} withdrawn: {reason}", expected.action.as_str());
        }
    }

    /// Perform `requested` if it is still the due action.
    fn perform_if_still_due(&self, requested: Pending) -> Option<PowerActionKind> {
        let pending = self.lock();
        let still_due = pending.as_ref().is_some_and(|entry| {
            entry.pending == requested && entry.pending.deadline_unix_ms <= self.clock.now_unix_ms()
        });
        if self.shared.stopped.load(Ordering::SeqCst)
            || self.shared.firing.load(Ordering::SeqCst)
            || !still_due
        {
            return None;
        }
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

    /// The backend, so a hand-back last check can read logind's inhibitors
    /// without holding the controller (and so without a reference cycle).
    pub(crate) fn backend(&self) -> Arc<dyn PowerBackend> {
        Arc::clone(&self.backend)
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
                        .pending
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

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<PendingEntry>> {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(target_os = "linux")]
const MAX_NOTICE_LOG: usize = 1024;

#[cfg(target_os = "linux")]
struct NoticeLog {
    offset: usize,
    entries: Vec<Notice>,
}

/// logind's notices and the daemon's barrier, in one ordered log per process. The
/// subscription that fills it is made once and replaced only when its stream
/// ends.
#[cfg(target_os = "linux")]
struct Notices {
    log: Mutex<NoticeLog>,
    /// Signalled when a notice or a barrier is recorded, or the stream ends.
    changed: Condvar,
    /// Set when the stream ends. Notices from a lost subscription cannot be
    /// trusted, so transitions following it fail.
    lost: AtomicBool,
    /// Keeps the bus connection the stream and the calls use open.
    connection: zbus::Connection,
    /// The serial of the next barrier.
    barriers: AtomicU64,
}

/// How long a barrier may take to come back on the bus before the power action is
/// refused.
#[cfg(target_os = "linux")]
const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
const BARRIER_PATH: &str = "/org/barge/barrier";
#[cfg(target_os = "linux")]
const BARRIER_INTERFACE: &str = "org.barge.Barrier";
#[cfg(target_os = "linux")]
const BARRIER_MEMBER: &str = "Mark";
#[cfg(target_os = "linux")]
const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";

#[cfg(target_os = "linux")]
impl Notices {
    fn lock(&self) -> std::sync::MutexGuard<'_, NoticeLog> {
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, notice: Notice) {
        let mut log = self.lock();
        log.entries.push(notice);
        if log.entries.len() > MAX_NOTICE_LOG {
            let drop_count = MAX_NOTICE_LOG / 2;
            log.entries.drain(..drop_count);
            log.offset = log.offset.saturating_add(drop_count);
        }
        self.changed.notify_all();
    }

    /// Files a message from the stream, if it is one the daemon follows.
    fn observe(&self, message: &zbus::message::Message) {
        let header = message.header();
        let (Some(interface), Some(member)) = (header.interface(), header.member()) else {
            return;
        };
        let notice = match (interface.as_str(), member.as_str()) {
            (LOGIND_MANAGER, "PrepareForSleep") => match message.body().deserialize::<bool>() {
                Ok(starting) => {
                    let monotonic = (!starting)
                        .then(|| clock_time(libc::CLOCK_MONOTONIC))
                        .flatten();
                    SLEEP_NOTICES.fetch_add(1, Ordering::SeqCst);
                    resume_tracker()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .observe_prepare_for_sleep(starting, monotonic);
                    Some(Notice::Logind {
                        action: PowerActionKind::Sleep,
                        starting,
                    })
                }
                Err(_) => {
                    mark_resume_unavailable();
                    None
                }
            },
            (LOGIND_MANAGER, "PrepareForShutdown") => message
                .body()
                .deserialize::<bool>()
                .ok()
                .map(|starting| Notice::Logind {
                    action: PowerActionKind::Shutdown,
                    starting,
                }),
            (BARRIER_INTERFACE, BARRIER_MEMBER) => message
                .body()
                .deserialize::<u64>()
                .ok()
                .map(Notice::Barrier),
            _ => None,
        };
        if let Some(notice) = notice {
            self.record(notice);
        }
    }

    /// Sends a barrier and waits for it to come back on the stream. The notices
    /// before it are the ones that arrived before the call, and the count of
    /// them is what the transition starts from.
    fn boundary_after_barrier(&self) -> Result<usize> {
        let serial = self.barriers.fetch_add(1, Ordering::SeqCst);
        futures_lite::future::block_on(self.connection.emit_signal::<&str, _, _, _, _>(
            None,
            BARRIER_PATH,
            BARRIER_INTERFACE,
            BARRIER_MEMBER,
            &serial,
        ))
        .map_err(|error| Error::new(format!("cannot mark the power call on the bus: {error}")))?;
        let deadline = Instant::now() + BARRIER_TIMEOUT;
        let mut log = self.lock();
        loop {
            if let Some(base) = boundary(&log.entries, serial) {
                return Ok(log.offset.saturating_add(base));
            }
            if self.lost.load(Ordering::SeqCst) {
                return Err(Error::new("the logind notice stream has ended"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::new(
                    "the bus did not return the power call's marker in time",
                ));
            }
            let (next, _) = self
                .changed
                .wait_timeout(log, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            log = next;
        }
    }

    /// The notices for `action` from `base` on, in arrival order.
    fn since(&self, action: PowerActionKind, base: usize) -> Vec<bool> {
        let log = self.lock();
        notices_since(&log.entries, base.saturating_sub(log.offset), action)
    }
}

/// The live subscription, if there is one. A lost one is replaced by the next
/// request.
#[cfg(target_os = "linux")]
static NOTICES: Mutex<Option<Arc<Notices>>> = Mutex::new(None);

/// logind's sleep and resume notices seen by this process. The idle hand-back
/// compares them between readings, so a sleep of a few seconds is noticed as
/// well as a long one (docs/knowledge/machines.md, "Keeping awake").
#[cfg(target_os = "linux")]
static SLEEP_NOTICES: AtomicU64 = AtomicU64::new(0);

/// Bumped whenever the notice subscription is replaced. A hand-back that
/// sampled the old subscription sees the change even when the notice count
/// happens to match, so a loss and a reconnection cannot hide a sleep.
#[cfg(target_os = "linux")]
static SLEEP_NOTICE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Continuity of the logind sleep-notice subscription: which subscription it is
/// and how many notices it has seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SleepNotices {
    /// The subscription generation; a replacement changes it.
    pub(crate) generation: u64,
    /// Sleep and resume notices seen on this process so far.
    pub(crate) count: u64,
}

#[cfg(target_os = "linux")]
static RESUME_TRACKER: Mutex<ResumeTracker> = Mutex::new(ResumeTracker::new());

/// The current sleep-notice subscription and its notice count, or `None` when
/// continuity cannot be established: this build has no notice stream, the
/// subscription failed, or the stream ended. Any change between two readings —
/// a new notice or a replaced subscription — means continuity was broken, and a
/// sleep of any length may have happened.
pub(crate) fn sleep_notices() -> Option<SleepNotices> {
    #[cfg(target_os = "linux")]
    {
        let notices = NOTICES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .cloned()?;
        if notices.lost.load(Ordering::SeqCst) {
            return None;
        }
        Some(SleepNotices {
            generation: SLEEP_NOTICE_GENERATION.load(Ordering::SeqCst),
            count: SLEEP_NOTICES.load(Ordering::SeqCst),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn resume_tracker() -> &'static Mutex<ResumeTracker> {
    &RESUME_TRACKER
}

#[cfg(target_os = "linux")]
fn mark_resume_unavailable() {
    resume_tracker()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .mark_unavailable();
}

#[cfg(target_os = "linux")]
fn notices() -> Result<Arc<Notices>> {
    let mut slot = NOTICES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let lost = slot
        .as_ref()
        .is_some_and(|notices| notices.lost.load(Ordering::SeqCst));
    if lost {
        mark_resume_unavailable();
    }
    // Only a live subscription exists between `live_or_subscribe` and the bump,
    // so a reader holding this lock always sees the new generation with the new
    // stream.
    let replacing = slot.as_ref().is_none_or(|_| lost);
    let result = live_or_subscribe(
        &mut slot,
        |notices| notices.lost.load(Ordering::SeqCst),
        subscribe,
    );
    if result.is_err() {
        mark_resume_unavailable();
    } else if replacing {
        SLEEP_NOTICE_GENERATION.fetch_add(1, Ordering::SeqCst);
    }
    result
}

#[cfg(target_os = "linux")]
fn subscribe() -> Result<Arc<Notices>> {
    use futures_lite::StreamExt;

    let connection = futures_lite::future::block_on(async {
        let connection = zbus::Connection::system()
            .await
            .map_err(|error| Error::new(format!("cannot reach the system D-Bus: {error}")))?;
        let dbus = zbus::fdo::DBusProxy::new(&connection)
            .await
            .map_err(|error| Error::new(format!("cannot reach the bus's match rules: {error}")))?;
        let rules = [
            logind_rule("PrepareForSleep")?,
            logind_rule("PrepareForShutdown")?,
            barrier_rule()?,
        ];
        for rule in rules {
            dbus.add_match_rule(rule)
                .await
                .map_err(|error| Error::new(format!("cannot follow logind's notices: {error}")))?;
        }
        Ok::<_, Error>(connection)
    })?;
    let mut messages = zbus::MessageStream::from(&connection);
    let notices = Arc::new(Notices {
        log: Mutex::new(NoticeLog {
            offset: 0,
            entries: Vec::new(),
        }),
        changed: Condvar::new(),
        lost: AtomicBool::new(false),
        connection,
        barriers: AtomicU64::new(0),
    });
    let watcher = Arc::clone(&notices);
    std::thread::Builder::new()
        .name("barged-logind".to_string())
        .spawn(move || {
            futures_lite::future::block_on(async {
                while let Some(message) = messages.next().await {
                    match message {
                        Ok(message) => watcher.observe(&message),
                        Err(_) => break,
                    }
                }
            });
            mark_resume_unavailable();
            watcher.lost.store(true, Ordering::SeqCst);
            watcher.changed.notify_all();
            eprintln!("barged: the logind notice stream has ended; the next power action subscribes again");
        })
        .map_err(|error| Error::new(format!("cannot start the logind notice watch: {error}")))?;
    Ok(notices)
}

#[cfg(target_os = "linux")]
fn logind_rule(member: &str) -> Result<zbus::MatchRule<'static>> {
    zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.login1")
        .interface(LOGIND_MANAGER)
        .member(member.to_string())
        .build()
        .map_err(|error| Error::new(format!("cannot match logind's {member}: {error}")))
}

#[cfg(target_os = "linux")]
fn barrier_rule() -> Result<zbus::MatchRule<'static>> {
    zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(BARRIER_INTERFACE)
        .member(BARRIER_MEMBER)
        .build()
        .map_err(|error| Error::new(format!("cannot match the barrier: {error}")))
}

/// An accepted logind action, followed through the notices sent since before its
/// call.
#[cfg(target_os = "linux")]
struct LogindTransition {
    action: PowerActionKind,
    base: usize,
    notices: Arc<Notices>,
}

#[cfg(target_os = "linux")]
impl PowerTransition for LogindTransition {
    fn wait(self: Box<Self>, stopping: &AtomicBool) -> TransitionEnd {
        let mut since = || -> std::result::Result<Vec<bool>, String> {
            if self.notices.lost.load(Ordering::SeqCst) {
                Err("the logind notices have stopped".to_string())
            } else {
                Ok(self.notices.since(self.action, self.base))
            }
        };
        settle(
            self.action,
            &mut since,
            stopping,
            START_TIMEOUT,
            POLL_INTERVAL,
        )
    }
}

/// One row of logind's `ListInhibitors`: what, who, why, mode, the owner's UID
/// and its PID.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
type InhibitorRow = (String, String, String, String, u32, u32);

/// Whether `rows` from logind's `ListInhibitors` include a blocking `sleep` or
/// `idle` inhibitor that is not barged's own.
///
/// `delay`-mode inhibitors only postpone a sleep their holder was asked for,
/// and this daemon's own locks are the ones about to be released, so neither
/// counts. Own locks are matched by PID, `own_pid`, never by the `who` string:
/// any process can call itself `barged`.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn has_foreign_block_inhibitor(rows: &[InhibitorRow], own_pid: u32) -> bool {
    rows.iter().any(|(what, _who, _why, mode, _uid, pid)| {
        mode == "block"
            && *pid != own_pid
            && what
                .split(':')
                .any(|kind| kind == "sleep" || kind == "idle")
    })
}

/// Linux's power backend: logind over the system bus.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Logind;

#[cfg(target_os = "linux")]
impl Logind {
    /// Create the logind backend and subscribe to sleep notices immediately so
    /// a resume before the first load or power request is never missed.
    pub fn new() -> Self {
        let _ = notices();
        Self
    }
}

#[cfg(target_os = "linux")]
impl Default for Logind {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "linux")]
impl PowerBackend for Logind {
    fn perform(&self, action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
        let notices = notices().map_err(|error| {
            Error::new(format!(
                "cannot follow logind for {}: {error}",
                action.as_str()
            ))
        })?;
        // The baseline is the position of a marker sent just before the call. A
        // notice logind sent earlier, even one this daemon has not yet read, is
        // before the marker, so it cannot be this action's.
        let base = notices.boundary_after_barrier()?;
        let method = logind_method(action)
            .ok_or_else(|| Error::new("cannot perform an unknown power action"))?;
        futures_lite::future::block_on(notices.connection.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some(LOGIND_MANAGER),
            method,
            // `interactive = false`: the polkit rule grants exactly these
            // three actions to the daemon's user, so no prompt is possible.
            &(false,),
        ))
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
        futures_lite::future::block_on(async {
            let connection = zbus::Connection::system()
                .await
                .map_err(|error| Error::new(format!("cannot reach the system D-Bus: {error}")))?;
            let reply = connection
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some("org.freedesktop.login1.Manager"),
                    "Inhibit",
                    &("sleep:idle", "barged", why, "block"),
                )
                .await
                .map_err(|error| {
                    Error::new(format!("logind refused an idle-sleep lock: {error}"))
                })?;
            // The reply carries the lock as a file descriptor. Keeping it open keeps
            // the lock; closing it is how logind learns the run is over.
            let lock: zbus::wire::OwnedFd = reply
                .body()
                .deserialize()
                .map_err(|error| Error::new(format!("logind sent no lock descriptor: {error}")))?;
            Ok(IdleInhibitor::new(lock))
        })
    }

    fn foreign_sleep_block(&self) -> Option<Result<bool>> {
        Some(futures_lite::future::block_on(async {
            let connection = zbus::Connection::system()
                .await
                .map_err(|error| Error::new(format!("cannot reach the system D-Bus: {error}")))?;
            let reply = connection
                .call_method(
                    Some("org.freedesktop.login1"),
                    "/org/freedesktop/login1",
                    Some(LOGIND_MANAGER),
                    "ListInhibitors",
                    &(),
                )
                .await
                .map_err(|error| {
                    Error::new(format!("logind refused to list inhibitors: {error}"))
                })?;
            let rows: Vec<InhibitorRow> = reply
                .body()
                .deserialize()
                .map_err(|error| Error::new(format!("logind sent no inhibitor list: {error}")))?;
            Ok(has_foreign_block_inhibitor(&rows, std::process::id()))
        }))
    }

    fn user_active(&self) -> Option<bool> {
        sample_logind_user_activity().user_active
    }

    fn user_activity(&self) -> UserActivity {
        sample_logind_user_activity()
    }
}

#[cfg(target_os = "linux")]
fn sample_logind_user_activity() -> UserActivity {
    let observed = futures_lite::future::block_on(async {
        let Ok(connection) = zbus::Connection::system().await else {
            return None;
        };
        let Ok(reply) = connection
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some(LOGIND_MANAGER),
                "ListSessions",
                &(),
            )
            .await
        else {
            return None;
        };
        // (id, uid, user, seat, object path) for each logind session.
        type SessionRow = (String, u32, String, String, zbus::wire::OwnedObjectPath);
        let Ok(sessions): std::result::Result<Vec<SessionRow>, _> = reply.body().deserialize()
        else {
            return None;
        };
        // SAFETY: geteuid has no preconditions and returns this process's effective UID.
        let own_uid = unsafe { libc::geteuid() };
        let mut observed = Vec::new();
        for (_id, uid, _user, seat, path) in sessions {
            if seat.is_empty() {
                continue;
            }
            let Ok(props_reply) = connection
                .call_method(
                    Some("org.freedesktop.login1"),
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "GetAll",
                    &(LOGIND_SESSION,),
                )
                .await
            else {
                observed.push(None);
                continue;
            };
            let Ok(props): std::result::Result<
                std::collections::HashMap<String, zbus::wire::OwnedVariant>,
                _,
            > = props_reply.body().deserialize() else {
                observed.push(None);
                continue;
            };
            observed.push(Some(ObservedSession {
                session_type: props
                    .get("Type")
                    .and_then(|v| <&str>::try_from(v).ok())
                    .map(str::to_owned),
                active: props.get("Active").and_then(|v| bool::try_from(v).ok()),
                locked_hint: props.get("LockedHint").and_then(|v| bool::try_from(v).ok()),
                own_user: uid == own_uid,
            }));
        }
        Some(observed)
    });
    let Some(observed) = observed else {
        return UserActivity::unknown();
    };
    evaluate_user_activity(&observed, || {
        let idle = mutter_idle_time_ms();
        (
            idle,
            idle.map_or(ResumeReading::Unknown, system_resume_reading),
        )
    })
}

#[cfg(target_os = "linux")]
const LOGIND_SESSION: &str = "org.freedesktop.login1.Session";

/// Query GNOME Mutter's `IdleMonitor` on the user session bus for real input
/// idle time in milliseconds. Returns `None` when Mutter or the session bus is
/// unavailable (for example on non-GNOME desktops).
#[cfg(target_os = "linux")]
fn mutter_idle_time_ms() -> Option<u64> {
    futures_lite::future::block_on(async {
        let session = zbus::Connection::session().await.ok()?;
        let reply = session
            .call_method(
                Some("org.gnome.Mutter.IdleMonitor"),
                "/org/gnome/Mutter/IdleMonitor/Core",
                Some("org.gnome.Mutter.IdleMonitor"),
                "GetIdletime",
                &(),
            )
            .await
            .ok()?;
        reply.body().deserialize::<u64>().ok()
    })
}

/// Input idle threshold for GNOME Mutter's `IdleMonitor` (5 minutes, in ms).
/// Below this threshold an active, unlocked graphical session counts as
/// `user_active = true`; at or above it, the user is considered idle even when
/// GNOME's `idle-delay` is 0 (screen blanking disabled).
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) const USER_ACTIVE_IDLE_THRESHOLD_MS: u64 = 5 * 60 * 1000;

/// What one reading of the idle counter says about the resume. The tracker
/// keeps the post-resume state, so every sampler reads the same story.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeReading {
    /// Resume evidence or synchronization is unavailable, so activity is unknown.
    Unknown,
    /// No resume is pending: the five-minute rule applies.
    Ordinary,
    /// The counter was untouched since the resume notice: idle, as resume grace.
    Proven,
    /// A resume is pending its first idle transition: active. That transition
    /// comes at `POST_RESUME_IDLE_MS` without input.
    AwaitingIdle,
    /// The first post-resume idle transition has happened and no input has
    /// followed it: idle.
    Idle,
}

/// Idle time that a counter reset within this many milliseconds of the resume
/// notice proves to be the resume itself, with no input since.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) const RESUME_PROOF_MS: u64 = 2_000;

/// Idle threshold for the first idle transition after a resume that is not
/// proven. The normal five-minute threshold applies again after that transition.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) const POST_RESUME_IDLE_MS: u64 = 60_000;

/// Input-instant readings jitter by the gap between the two reads that make
/// them. A real input after a transition moves the instant by at least the
/// idle time that preceded it, far beyond this tolerance.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
const RESUME_INPUT_TOLERANCE_MS: u64 = 1_000;

/// Where the post-resume sequence stands.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostResume {
    /// No idle transition since the resume: active until the post-resume threshold.
    AwaitingFirstIdle,
    /// The first idle transition was reported. Idle holds until input after
    /// `last_input`, a time since resume read from the counter.
    IdleUntilInput { last_input: Duration, proven: bool },
    /// A threshold event reported idle without an input timestamp.
    ThresholdIdle,
    /// Input followed the transition: the five-minute rule applies again.
    Settled,
}

/// Small state seam for the logind resume instant and the post-resume sequence.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct ResumeTracker {
    evidence: ResumeEvidence,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, Default)]
enum ResumeEvidence {
    #[default]
    NotSeen,
    Resumed {
        at: Duration,
        stage: PostResume,
    },
    Unavailable,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
impl ResumeTracker {
    #[cfg(target_os = "linux")]
    const fn new() -> Self {
        Self {
            evidence: ResumeEvidence::NotSeen,
        }
    }

    /// Record the monotonic timestamp only for logind's end-of-sleep notice.
    pub(crate) fn observe_prepare_for_sleep(
        &mut self,
        starting: bool,
        monotonic: Option<Duration>,
    ) {
        if !starting {
            self.evidence = match monotonic {
                Some(at) => ResumeEvidence::Resumed {
                    at,
                    stage: PostResume::AwaitingFirstIdle,
                },
                None => ResumeEvidence::Unavailable,
            };
        }
    }

    fn mark_unavailable(&mut self) {
        self.evidence = ResumeEvidence::Unavailable;
    }

    /// The idle threshold for the next idle transition.
    pub(crate) fn idle_threshold_ms(&self) -> u64 {
        match self.evidence {
            ResumeEvidence::Resumed {
                stage: PostResume::AwaitingFirstIdle,
                ..
            } => POST_RESUME_IDLE_MS,
            _ => USER_ACTIVE_IDLE_THRESHOLD_MS,
        }
    }

    /// Advance the idle sequence for a source that supplies transitions
    /// without a counter or an input timestamp.
    pub(crate) fn threshold_transition(&mut self, idled: bool) {
        if let ResumeEvidence::Resumed { stage, .. } = &mut self.evidence {
            match (*stage, idled) {
                (PostResume::AwaitingFirstIdle, true) => *stage = PostResume::ThresholdIdle,
                (PostResume::IdleUntilInput { .. } | PostResume::ThresholdIdle, false) => {
                    *stage = PostResume::Settled;
                }
                _ => {}
            }
        }
    }

    /// Read the idle counter at `monotonic` and advance the post-resume sequence.
    pub(crate) fn reading(&mut self, monotonic: Duration, idle_ms: u64) -> ResumeReading {
        let (at, stage) = match &mut self.evidence {
            ResumeEvidence::NotSeen => return ResumeReading::Ordinary,
            ResumeEvidence::Unavailable => return ResumeReading::Unknown,
            ResumeEvidence::Resumed { at, stage } => (*at, stage),
        };
        let elapsed = monotonic.saturating_sub(at);
        let idle = Duration::from_millis(idle_ms);
        // Time since resume of the last input the counter shows.
        let last_input = elapsed.saturating_sub(idle);
        let tolerance = Duration::from_millis(RESUME_INPUT_TOLERANCE_MS);
        match *stage {
            PostResume::Settled => return ResumeReading::Ordinary,
            PostResume::ThresholdIdle => {
                // A counter source has replaced the event-only source.
                *stage = PostResume::Settled;
                return ResumeReading::Ordinary;
            }
            PostResume::IdleUntilInput {
                last_input: reported,
                proven,
            } => {
                if last_input <= reported + tolerance {
                    return if proven {
                        ResumeReading::Proven
                    } else {
                        ResumeReading::Idle
                    };
                }
                // Input after the first idle transition ends the post-resume
                // sequence, proven or not: the normal five-minute rule applies at
                // once. A late wake reset that arrives after a proven idle is read
                // by the same rule, which accepts a longer wait on that path.
                *stage = PostResume::Settled;
                return ResumeReading::Ordinary;
            }
            PostResume::AwaitingFirstIdle => {}
        }
        if last_input <= Duration::from_millis(RESUME_PROOF_MS) {
            *stage = PostResume::IdleUntilInput {
                last_input,
                proven: true,
            };
            ResumeReading::Proven
        } else if idle_ms >= POST_RESUME_IDLE_MS {
            *stage = PostResume::IdleUntilInput {
                last_input,
                proven: false,
            };
            ResumeReading::Idle
        } else {
            ResumeReading::AwaitingIdle
        }
    }
}

#[cfg(target_os = "linux")]
fn system_resume_reading(idle_ms: u64) -> ResumeReading {
    let Ok(notices) = notices() else {
        return ResumeReading::Unknown;
    };
    synchronized_resume_reading(
        || notices.boundary_after_barrier().map(|_| ()),
        || clock_time(libc::CLOCK_MONOTONIC),
        idle_ms,
        resume_tracker(),
    )
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn synchronized_resume_reading(
    synchronize: impl FnOnce() -> Result<()>,
    monotonic: impl FnOnce() -> Option<Duration>,
    idle_ms: u64,
    tracker: &Mutex<ResumeTracker>,
) -> ResumeReading {
    // Synchronize before taking the tracker lock: the barrier may record notices
    // into it.
    let synchronized = synchronize().is_ok();
    let monotonic = if synchronized { monotonic() } else { None };
    let mut tracker = tracker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match monotonic {
        Some(monotonic) => tracker.reading(monotonic, idle_ms),
        None => {
            tracker.mark_unavailable();
            ResumeReading::Unknown
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn clock_time(clock: libc::clockid_t) -> Option<Duration> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `value` points to a writable timespec for the duration of the call.
    if unsafe { libc::clock_gettime(clock, &mut value) } != 0 {
        return None;
    }
    let seconds = u64::try_from(value.tv_sec).ok()?;
    let nanoseconds = u32::try_from(value.tv_nsec).ok()?;
    (nanoseconds < 1_000_000_000).then(|| Duration::new(seconds, nanoseconds))
}

/// Raw properties observed for one seated logind session.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedSession {
    pub(crate) session_type: Option<String>,
    pub(crate) active: Option<bool>,
    pub(crate) locked_hint: Option<bool>,
    pub(crate) own_user: bool,
}

/// Observed state of one seated logind session.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionActivity {
    /// Confirmed active, unlocked, non-idle graphical session.
    Active,
    /// Confirmed not an active, unlocked, non-idle graphical session.
    Inactive,
    /// Required session properties could not be read or parsed.
    Unknown,
}

/// Classify a seated logind session using Mutter's idle time when available.
///
/// `IdleHint` is deliberately not used as a fallback: logind does not expose
/// whether the desktop has a non-zero idle delay, so an active session with a
/// missing Mutter reading remains unknown.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn classify_session(
    session_type: Option<&str>,
    active: Option<bool>,
    locked_hint: Option<bool>,
    idle_time_ms: Option<u64>,
    resume: ResumeReading,
) -> SessionObservation {
    let Some(session_type) = session_type else {
        return SessionObservation::unknown();
    };
    if !matches!(session_type, "x11" | "wayland") {
        return SessionObservation::inactive(UserActivitySource::Logind);
    }
    if active == Some(false) || locked_hint == Some(true) {
        return SessionObservation::inactive(UserActivitySource::Logind);
    }
    if active != Some(true) || locked_hint != Some(false) {
        return SessionObservation::unknown();
    }
    let Some(idle_time_ms) = idle_time_ms else {
        return SessionObservation::unknown();
    };
    match resume {
        ResumeReading::Proven => {
            return SessionObservation::inactive(UserActivitySource::ResumeGrace);
        }
        ResumeReading::Idle => {
            return SessionObservation::inactive(UserActivitySource::IdleMonitor)
        }
        ResumeReading::AwaitingIdle => {
            return SessionObservation {
                activity: SessionActivity::Active,
                source: UserActivitySource::IdleMonitor,
            };
        }
        ResumeReading::Ordinary | ResumeReading::Unknown => {}
    }
    if idle_time_ms >= USER_ACTIVE_IDLE_THRESHOLD_MS {
        SessionObservation::inactive(UserActivitySource::IdleMonitor)
    } else if resume == ResumeReading::Unknown {
        SessionObservation::unknown()
    } else {
        SessionObservation {
            activity: SessionActivity::Active,
            source: UserActivitySource::IdleMonitor,
        }
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionObservation {
    pub(crate) activity: SessionActivity,
    pub(crate) source: UserActivitySource,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
impl SessionObservation {
    fn unknown() -> Self {
        Self {
            activity: SessionActivity::Unknown,
            source: UserActivitySource::Unknown,
        }
    }

    fn inactive(source: UserActivitySource) -> Self {
        Self {
            activity: SessionActivity::Inactive,
            source,
        }
    }
}

/// Evaluate `user_active` across all seated sessions, lazily querying
/// `idle_time_ms` at most once for graphical sessions owned by this user.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn evaluate_user_activity(
    sessions: &[Option<ObservedSession>],
    mut idle_observation: impl FnMut() -> (Option<u64>, ResumeReading),
) -> UserActivity {
    let mut cached_idle: Option<(Option<u64>, ResumeReading)> = None;
    let mut activities = Vec::with_capacity(sessions.len());
    for entry in sessions {
        let Some(session) = entry else {
            activities.push(SessionObservation::unknown());
            continue;
        };
        let is_graphical = session
            .session_type
            .as_deref()
            .is_some_and(|t| matches!(t, "x11" | "wayland"));
        let session_idle = if is_graphical
            && session.own_user
            && session.active != Some(false)
            && session.locked_hint != Some(true)
        {
            *cached_idle.get_or_insert_with(&mut idle_observation)
        } else {
            (None, ResumeReading::Ordinary)
        };
        activities.push(classify_session(
            session.session_type.as_deref(),
            session.active,
            session.locked_hint,
            session_idle.0,
            session_idle.1,
        ));
    }
    aggregate_user_activity(activities)
}

/// Combine seated session observations and retain the source that decided them.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn aggregate_user_activity(
    sessions: impl IntoIterator<Item = SessionObservation>,
) -> UserActivity {
    let mut saw_unknown = false;
    let mut source = UserActivitySource::Logind;
    for session in sessions {
        match session.activity {
            SessionActivity::Active => {
                return UserActivity {
                    user_active: Some(true),
                    source: session.source,
                };
            }
            SessionActivity::Unknown => saw_unknown = true,
            SessionActivity::Inactive => match session.source {
                UserActivitySource::ResumeGrace => source = UserActivitySource::ResumeGrace,
                UserActivitySource::IdleMonitor if source != UserActivitySource::ResumeGrace => {
                    source = UserActivitySource::IdleMonitor;
                }
                UserActivitySource::Logind
                | UserActivitySource::PresenceFile
                | UserActivitySource::Unknown => {}
                UserActivitySource::IdleMonitor => {}
            },
        }
    }
    if saw_unknown {
        UserActivity::unknown()
    } else {
        UserActivity {
            user_active: Some(false),
            source,
        }
    }
}

/// Every non-Linux build: state works, power does not. Requests are refused
/// as unsupported, so `perform` is only a guard for a caller that skips that.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

#[cfg(not(target_os = "linux"))]
impl PowerBackend for Unavailable {
    fn supported(&self) -> bool {
        false
    }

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
    use std::sync::atomic::AtomicBool;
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

    #[test]
    fn only_foreign_block_sleep_or_idle_inhibitors_count() {
        // The row's PID is 42; the daemon in these tests is 7.
        let row = |what: &str, who: &str, mode: &str, pid: u32| {
            (
                what.to_string(),
                who.to_string(),
                "why".to_string(),
                mode.to_string(),
                1000,
                pid,
            )
        };
        assert!(!has_foreign_block_inhibitor(&[], 7));
        // The daemon's own locks are the ones about to be released.
        assert!(!has_foreign_block_inhibitor(
            &[row("sleep:idle", "barged", "block", 7)],
            7
        ));
        // A process that calls itself "barged" is foreign: only the PID counts.
        assert!(has_foreign_block_inhibitor(
            &[row("sleep:idle", "barged", "block", 42)],
            7
        ));
        // A delay inhibitor only postpones a sleep its holder asked for.
        assert!(!has_foreign_block_inhibitor(
            &[row("sleep:idle", "player", "delay", 42)],
            7
        ));
        // Shutdown-only and handle-power-key inhibitors are unrelated.
        assert!(!has_foreign_block_inhibitor(
            &[row("shutdown", "updater", "block", 42)],
            7
        ));
        assert!(has_foreign_block_inhibitor(
            &[row("idle", "streamer", "block", 42)],
            7
        ));
        assert!(has_foreign_block_inhibitor(
            &[row("sleep", "game", "block", 42)],
            7
        ));
        assert!(has_foreign_block_inhibitor(
            &[
                row("sleep:idle", "barged", "block", 7),
                row("idle", "game", "block", 42)
            ],
            7
        ));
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

    #[derive(Debug)]
    struct NoBackend;

    impl PowerBackend for NoBackend {
        fn supported(&self) -> bool {
            false
        }

        fn perform(&self, _: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            Err(Error::new("an unsupported build must not perform"))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("an unsupported build takes no sleep lock"))
        }
    }

    #[test]
    fn an_unsupported_backend_refuses_before_any_countdown() {
        let controller = PowerController::new(Arc::new(NoBackend), Arc::new(SystemClock));
        assert!(!controller.supported());
        assert_eq!(
            controller.request(PowerActionKind::Sleep, 0),
            Err(RequestError::Unsupported)
        );
        assert_eq!(controller.pending(), None);
        assert!(!controller.cancel());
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

    /// Returns the notices in `logs[i]` from `base` on, one log per read. The
    /// last log repeats. Returns the outcome and how many reads it took.
    fn settle_logs(
        action: PowerActionKind,
        base: usize,
        logs: &[Vec<bool>],
        stopping: bool,
        start_timeout: Duration,
    ) -> (TransitionEnd, usize) {
        let flag = AtomicBool::new(stopping);
        let mut reads = 0;
        let end = {
            let mut since = || -> std::result::Result<Vec<bool>, String> {
                let log = &logs[reads.min(logs.len() - 1)];
                reads += 1;
                Ok(log.get(base..).unwrap_or(&[]).to_vec())
            };
            settle(
                action,
                &mut since,
                &flag,
                start_timeout,
                Duration::from_millis(1),
            )
        };
        (end, reads)
    }

    #[test]
    fn a_queued_end_from_an_earlier_transition_does_not_settle_the_new_one() {
        // An earlier sleep's start was counted before this call. Its end is still
        // queued, so it arrives after the call, ahead of this sleep's start.
        let logs = [
            vec![true],
            vec![true, false, true],
            vec![true, false, true, false],
        ];
        let (end, reads) = settle_logs(
            PowerActionKind::Sleep,
            1,
            &logs,
            false,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Completed);
        assert_eq!(
            reads, 3,
            "the queued end must not settle the transition early"
        );
    }

    #[test]
    fn a_queued_end_from_an_earlier_shutdown_does_not_settle_the_new_one() {
        // A shutdown that has started waits for its end with no timeout, so the
        // test stops the wait after three reads and checks it never settled.
        let logs = [vec![true], vec![true, false, true], vec![true, false, true]];
        let flag = AtomicBool::new(false);
        let mut reads = 0;
        let end = {
            let mut since = || -> std::result::Result<Vec<bool>, String> {
                let log = &logs[reads.min(logs.len() - 1)];
                reads += 1;
                if reads == 3 {
                    flag.store(true, Ordering::SeqCst);
                }
                Ok(log.get(1..).unwrap_or(&[]).to_vec())
            };
            settle(
                PowerActionKind::Shutdown,
                &mut since,
                &flag,
                Duration::from_secs(5),
                Duration::from_millis(1),
            )
        };
        assert_eq!(
            end,
            TransitionEnd::Interrupted,
            "the new shutdown is still open"
        );
        assert_eq!(reads, 3);
    }

    #[test]
    fn a_transition_that_begins_and_ends_before_the_first_check_completes() {
        let (end, reads) = settle_logs(
            PowerActionKind::Sleep,
            0,
            &[vec![true, false]],
            false,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Completed);
        assert_eq!(reads, 1);
    }

    #[test]
    fn a_sleep_completes_after_a_delayed_start() {
        let logs = [vec![], vec![], vec![true], vec![true, false]];
        let (end, _) = settle_logs(
            PowerActionKind::Sleep,
            0,
            &logs,
            false,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Completed);
    }

    #[test]
    fn a_shutdown_that_starts_and_ends_while_the_daemon_lives_fails() {
        let logs = [vec![true], vec![true, false]];
        let (end, _) = settle_logs(
            PowerActionKind::Shutdown,
            0,
            &logs,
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
        let (end, _) = settle_logs(
            PowerActionKind::Restart,
            0,
            &[vec![true, false]],
            false,
            Duration::from_secs(5),
        );
        assert!(matches!(end, TransitionEnd::Failed(_)), "{end:?}");
    }

    #[test]
    fn notices_from_before_the_call_do_not_count_as_this_action() {
        // The base is past an earlier sleep's start and end, so none is new.
        let (end, _) = settle_logs(
            PowerActionKind::Sleep,
            2,
            &[vec![true, false]],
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
        let (end, _) = settle_logs(
            PowerActionKind::Restart,
            0,
            &[vec![]],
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
        let mut since = || Err("the notices have stopped".to_string());
        let end = settle(
            PowerActionKind::Sleep,
            &mut since,
            &flag,
            Duration::from_secs(5),
            Duration::from_millis(1),
        );
        assert!(matches!(end, TransitionEnd::Failed(_)), "{end:?}");
    }

    #[test]
    fn stopping_interrupts_a_transition_at_once() {
        let (end, _) = settle_logs(
            PowerActionKind::Sleep,
            0,
            &[vec![true]],
            true,
            Duration::from_secs(5),
        );
        assert_eq!(end, TransitionEnd::Interrupted);
    }

    #[derive(Debug)]
    struct Live {
        lost: AtomicBool,
    }

    fn is_lost(live: &Live) -> bool {
        live.lost.load(Ordering::SeqCst)
    }

    fn live() -> Arc<Live> {
        Arc::new(Live {
            lost: AtomicBool::new(false),
        })
    }

    #[test]
    fn a_failed_subscription_is_tried_again_on_the_next_request() {
        let mut slot: Option<Arc<Live>> = None;
        let tracker = Mutex::new(ResumeTracker::default());
        let first = live_or_subscribe(&mut slot, is_lost, || {
            Err(Error::new("the system bus is unavailable"))
        });
        assert!(first.is_err());
        assert!(slot.is_none(), "a failed attempt leaves nothing behind");
        tracker.lock().unwrap().mark_unavailable();
        let second = live_or_subscribe(&mut slot, is_lost, || Ok(live()));
        assert!(second.is_ok(), "the next request subscribes");
        assert_eq!(
            tracker
                .lock()
                .unwrap()
                .reading(Duration::from_secs(8), 8_000),
            ResumeReading::Unknown,
            "a new stream cannot recover notices missed while disconnected"
        );
    }

    #[test]
    fn a_live_subscription_is_kept_and_a_lost_one_is_replaced() {
        let mut slot = None;
        let tracker = Mutex::new(ResumeTracker::default());
        let first = live_or_subscribe(&mut slot, is_lost, || Ok(live())).unwrap();
        let same = live_or_subscribe(&mut slot, is_lost, || {
            Err(Error::new("a live subscription is not made again"))
        })
        .unwrap();
        assert!(Arc::ptr_eq(&first, &same));
        first.lost.store(true, Ordering::SeqCst);
        tracker.lock().unwrap().mark_unavailable();
        let replaced = live_or_subscribe(&mut slot, is_lost, || Ok(live())).unwrap();
        assert!(!Arc::ptr_eq(&first, &replaced));
        assert_eq!(
            tracker
                .lock()
                .unwrap()
                .reading(Duration::from_secs(8), 8_000),
            ResumeReading::Unknown,
            "replacing a lost stream preserves uncertainty about missed resumes"
        );
    }

    /// Settles the logs in turn, counting from the barrier `serial`. Once every
    /// scripted log has been read, the transition is stopped, so a transition that
    /// never settles ends instead of waiting.
    fn settle_barrier_logs(
        action: PowerActionKind,
        serial: u64,
        logs: &[Vec<Notice>],
    ) -> (TransitionEnd, usize) {
        let base = boundary(&logs[0], serial).expect("the barrier is in the first log");
        let flag = AtomicBool::new(false);
        let mut reads = 0;
        let end = {
            let mut since = || -> std::result::Result<Vec<bool>, String> {
                let log = &logs[reads.min(logs.len() - 1)];
                reads += 1;
                if reads >= logs.len() {
                    flag.store(true, Ordering::SeqCst);
                }
                Ok(notices_since(log, base, action))
            };
            settle(
                action,
                &mut since,
                &flag,
                Duration::from_secs(5),
                Duration::from_millis(1),
            )
        };
        (end, reads)
    }

    fn logind(action: PowerActionKind, starting: bool) -> Notice {
        Notice::Logind { action, starting }
    }

    #[test]
    fn an_earlier_pair_delivered_before_the_barrier_does_not_settle_a_new_sleep() {
        // The earlier sleep's start and end are before the barrier, though this
        // daemon had not read them yet. Only the sleep after the barrier counts.
        let before = vec![
            logind(PowerActionKind::Sleep, true),
            logind(PowerActionKind::Sleep, false),
            Notice::Barrier(1),
        ];
        let mut started = before.clone();
        started.push(logind(PowerActionKind::Sleep, true));
        let mut ended = started.clone();
        ended.push(logind(PowerActionKind::Sleep, false));
        let logs = [before, started, ended];
        let (end, reads) = settle_barrier_logs(PowerActionKind::Sleep, 1, &logs);
        assert_eq!(end, TransitionEnd::Completed);
        assert_eq!(
            reads, 3,
            "the earlier pair must not settle the new sleep early"
        );
    }

    #[test]
    fn an_earlier_end_delivered_after_the_barrier_does_not_settle_a_new_sleep() {
        // The earlier sleep's start was before the barrier and its end was still
        // queued after it. The end is skipped, so the new sleep settles on its own
        // end.
        let before = vec![logind(PowerActionKind::Sleep, true), Notice::Barrier(1)];
        let mut earlier_end = before.clone();
        earlier_end.push(logind(PowerActionKind::Sleep, false));
        let mut started = earlier_end.clone();
        started.push(logind(PowerActionKind::Sleep, true));
        let mut ended = started.clone();
        ended.push(logind(PowerActionKind::Sleep, false));
        let logs = [before, earlier_end, started, ended];
        let (end, reads) = settle_barrier_logs(PowerActionKind::Sleep, 1, &logs);
        assert_eq!(end, TransitionEnd::Completed);
        assert_eq!(reads, 4);
    }

    #[test]
    fn an_earlier_failed_shutdown_end_does_not_settle_a_new_shutdown() {
        // A shutdown that failed earlier ends after the barrier. The new shutdown
        // has started but has not ended, so the transition stays open.
        let before = vec![logind(PowerActionKind::Shutdown, true), Notice::Barrier(1)];
        let mut earlier_end = before.clone();
        earlier_end.push(logind(PowerActionKind::Shutdown, false));
        let mut started = earlier_end.clone();
        started.push(logind(PowerActionKind::Shutdown, true));
        let logs = [before, earlier_end, started];
        let (end, reads) = settle_barrier_logs(PowerActionKind::Shutdown, 1, &logs);
        assert_eq!(
            end,
            TransitionEnd::Interrupted,
            "the new shutdown has not ended"
        );
        assert_eq!(reads, 3);
    }

    #[test]
    fn a_barrier_that_has_not_arrived_has_no_boundary() {
        let log = vec![logind(PowerActionKind::Sleep, true)];
        assert_eq!(boundary(&log, 7), None);
    }

    #[test]
    fn restart_and_shutdown_share_loginds_shutdown_notice() {
        let log = vec![
            logind(PowerActionKind::Sleep, true),
            logind(PowerActionKind::Shutdown, true),
            logind(PowerActionKind::Shutdown, false),
        ];
        assert_eq!(notices_since(&log, 0, PowerActionKind::Sleep), vec![true]);
        assert_eq!(
            notices_since(&log, 0, PowerActionKind::Restart),
            vec![true, false]
        );
        assert_eq!(
            notices_since(&log, 0, PowerActionKind::Shutdown),
            vec![true, false]
        );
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
            let mut since = || -> std::result::Result<Vec<bool>, String> { Ok(vec![true]) };
            settle(
                PowerActionKind::Sleep,
                &mut since,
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
    fn a_hand_back_countdown_is_withdrawn_when_its_last_check_refuses() {
        let (controller, backend, clock) = controller();
        let allow = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&allow);
        controller
            .request_handback(
                PowerActionKind::Sleep,
                15,
                Arc::new(move || {
                    if flag.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        Err("the desk is active".to_string())
                    }
                }),
            )
            .unwrap();
        clock.advance(15_000);
        assert_eq!(controller.fire_due(), None);
        assert_eq!(controller.pending(), None);
        assert!(backend.called().is_empty());
    }

    #[test]
    fn a_hand_back_countdown_that_passes_its_last_check_fires() {
        let (controller, backend, clock) = controller();
        let allow = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&allow);
        controller
            .request_handback(
                PowerActionKind::Sleep,
                15,
                Arc::new(move || {
                    if flag.load(Ordering::SeqCst) {
                        Ok(())
                    } else {
                        Err("the desk is active".to_string())
                    }
                }),
            )
            .unwrap();
        clock.advance(15_000);
        assert_eq!(controller.fire_due(), Some(PowerActionKind::Sleep));
        assert_eq!(backend.called(), vec![PowerActionKind::Sleep]);
    }

    #[test]
    fn new_work_withdraws_a_hand_back_countdown_but_not_a_caller_countdown() {
        let (controller, _backend, _clock) = controller();
        controller
            .request_handback(PowerActionKind::Sleep, 60, Arc::new(|| Ok(())))
            .unwrap();
        assert!(controller.cancel_handback());
        assert_eq!(controller.pending(), None);

        let caller = controller.request(PowerActionKind::Restart, 30).unwrap();
        assert!(!controller.cancel_handback());
        assert_eq!(controller.pending(), Some(caller));
    }

    #[test]
    fn cancel_if_leaves_a_different_countdown_alone() {
        let (controller, backend, clock) = controller();
        let ours = controller.request(PowerActionKind::Sleep, 60).unwrap();
        // A countdown a caller owns is not stopped by the hand-back's token.
        let other = barge_machine::Pending {
            action: PowerActionKind::Restart,
            deadline_unix_ms: ours.deadline_unix_ms,
        };
        assert!(!controller.cancel_if(other));
        assert_eq!(controller.pending(), Some(ours));

        assert!(controller.cancel_if(ours));
        assert_eq!(controller.pending(), None);
        // The token stops working once the action is gone.
        assert!(!controller.cancel_if(ours));
        clock.advance(60_000);
        assert_eq!(controller.fire_due(), None);
        assert!(backend.called().is_empty());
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
        let methods: Vec<Option<&str>> = [
            PowerActionKind::Sleep,
            PowerActionKind::Restart,
            PowerActionKind::Shutdown,
        ]
        .into_iter()
        .map(logind_method)
        .collect();
        assert_eq!(
            methods,
            vec![Some("Suspend"), Some("Reboot"), Some("PowerOff")]
        );
        assert_eq!(logind_method(PowerActionKind::Unknown), None);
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

    #[test]
    fn session_user_active_requires_graphical_active_unlocked_and_idle_measurement() {
        let idle_session = classify_session(
            Some("wayland"),
            Some(true),
            Some(false),
            Some(1_000),
            ResumeReading::Ordinary,
        );
        assert_eq!(idle_session.activity, SessionActivity::Active);
        assert_eq!(idle_session.source, UserActivitySource::IdleMonitor);
        assert_eq!(
            classify_session(
                Some("x11"),
                Some(true),
                Some(false),
                Some(1_000),
                ResumeReading::Ordinary,
            )
            .activity,
            SessionActivity::Active
        );
        assert_eq!(
            classify_session(Some("tty"), None, None, None, ResumeReading::Ordinary).activity,
            SessionActivity::Inactive
        );
        assert_eq!(
            classify_session(
                Some("wayland"),
                Some(false),
                None,
                None,
                ResumeReading::Ordinary,
            )
            .activity,
            SessionActivity::Inactive
        );
        assert_eq!(
            classify_session(
                Some("wayland"),
                Some(true),
                Some(true),
                Some(1_000),
                ResumeReading::Ordinary,
            )
            .activity,
            SessionActivity::Inactive
        );

        // Missing or unreadable properties and idle time remain unknown.
        assert_eq!(
            classify_session(
                None,
                Some(true),
                Some(false),
                Some(1_000),
                ResumeReading::Ordinary
            )
            .activity,
            SessionActivity::Unknown
        );
        assert_eq!(
            classify_session(
                Some("wayland"),
                None,
                Some(false),
                Some(1_000),
                ResumeReading::Ordinary,
            )
            .activity,
            SessionActivity::Unknown
        );
        assert_eq!(
            classify_session(
                Some("wayland"),
                Some(true),
                Some(false),
                None,
                ResumeReading::Ordinary,
            )
            .activity,
            SessionActivity::Unknown
        );

        // Any active session wins; unknown prevents a false inactive result.
        assert_eq!(
            aggregate_user_activity([]),
            UserActivity {
                user_active: Some(false),
                source: UserActivitySource::Logind,
            }
        );
        assert_eq!(
            aggregate_user_activity([
                SessionObservation::inactive(UserActivitySource::Logind),
                SessionObservation::inactive(UserActivitySource::IdleMonitor),
            ]),
            UserActivity {
                user_active: Some(false),
                source: UserActivitySource::IdleMonitor,
            }
        );
        assert_eq!(
            aggregate_user_activity([
                SessionObservation::inactive(UserActivitySource::Logind),
                SessionObservation::unknown(),
            ]),
            UserActivity::unknown()
        );
        assert_eq!(
            aggregate_user_activity([
                SessionObservation::unknown(),
                SessionObservation {
                    activity: SessionActivity::Active,
                    source: UserActivitySource::IdleMonitor,
                },
            ]),
            UserActivity {
                user_active: Some(true),
                source: UserActivitySource::IdleMonitor,
            }
        );
    }

    #[test]
    fn resume_reset_idle_is_not_activity_but_new_input_is() {
        let session = Some(ObservedSession {
            session_type: Some("wayland".to_owned()),
            active: Some(true),
            locked_hint: Some(false),
            own_user: true,
        });
        let sample = |tracker: &mut ResumeTracker, monotonic_s: u64, idle_ms: u64| {
            evaluate_user_activity(std::slice::from_ref(&session), || {
                let reading = tracker.reading(Duration::from_secs(monotonic_s), idle_ms);
                (Some(idle_ms), reading)
            })
        };
        let noticed_at_1000 = || {
            let mut tracker = ResumeTracker::default();
            tracker.observe_prepare_for_sleep(false, Some(Duration::from_secs(1_000)));
            tracker
        };

        // A counter untouched since the notice is the resume: idle, as grace.
        let mut tracker = noticed_at_1000();
        let proven = sample(&mut tracker, 1_008, 8_000);
        assert_eq!(proven.user_active, Some(false));
        assert_eq!(proven.source, UserActivitySource::ResumeGrace);

        // A reset five seconds after the notice may be the wake or input: active.
        let mut tracker = noticed_at_1000();
        let ambiguous = sample(&mut tracker, 1_005, 0);
        assert_eq!(ambiguous.user_active, Some(true));
        assert_eq!(ambiguous.source, UserActivitySource::IdleMonitor);

        // Input 35 s after the notice is past the old reset window, but the first
        // idle transition is still ahead: active, bounded at 60 s of idle.
        let later_input = sample(&mut tracker, 1_040, 0);
        assert_eq!(later_input.user_active, Some(true));
        // Sixty seconds of idle after that input is the first idle transition.
        let first_idle = sample(&mut tracker, 1_100, 60_000);
        assert_eq!(first_idle.user_active, Some(false));
        assert_eq!(first_idle.source, UserActivitySource::IdleMonitor);
        // Idle holds until input; then the five-minute rule applies again.
        let still_idle = sample(&mut tracker, 1_200, 160_000);
        assert_eq!(still_idle.user_active, Some(false));
        let quiet_after_input = sample(&mut tracker, 1_300, 1_000);
        assert_eq!(quiet_after_input.user_active, Some(true));
        assert_eq!(quiet_after_input.source, UserActivitySource::IdleMonitor);

        // Before any resume is observed, the idle monitor's behaviour holds.
        let mut no_resume = ResumeTracker::default();
        let before_resume = sample(&mut no_resume, 1_000, 16_870);
        assert_eq!(before_resume.user_active, Some(true));
        assert_eq!(before_resume.source, UserActivitySource::IdleMonitor);

        // Missing idle time or an unavailable resume clock stays unknown.
        let idle_error = evaluate_user_activity(std::slice::from_ref(&session), || {
            (None, ResumeReading::Ordinary)
        });
        assert_eq!(idle_error, UserActivity::unknown());
        let mut unavailable = ResumeTracker::default();
        unavailable.observe_prepare_for_sleep(false, None);
        let clock_error = sample(&mut unavailable, 1_000, 1_000);
        assert_eq!(clock_error, UserActivity::unknown());
    }

    #[test]
    fn resume_tracker_uses_the_logind_resume_instant() {
        let mut tracker = ResumeTracker::default();
        // Before logind's notice nothing is pending, whatever the counter says.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_016), 16_000),
            ResumeReading::Ordinary
        );
        // A start-of-sleep notice starts no resume.
        tracker.observe_prepare_for_sleep(true, Some(Duration::from_secs(1_000)));
        assert_eq!(
            tracker.reading(Duration::from_secs(1_016), 16_000),
            ResumeReading::Ordinary
        );
        // Only the end-of-sleep notice does, and its untouched counter is proven.
        tracker.observe_prepare_for_sleep(false, Some(Duration::from_secs(1_000)));
        assert_eq!(
            tracker.reading(Duration::from_secs(1_016), 16_000),
            ResumeReading::Proven
        );
    }

    #[test]
    fn resume_proof_edge_is_two_seconds() {
        let reading_at = |elapsed_ms: u64, idle_ms: u64| {
            let mut tracker = ResumeTracker::default();
            tracker.observe_prepare_for_sleep(false, Some(Duration::ZERO));
            tracker.reading(Duration::from_millis(elapsed_ms), idle_ms)
        };
        // An untouched counter reads at least the elapsed time: the resume itself.
        assert_eq!(reading_at(90_000, 90_000), ResumeReading::Proven);
        // A reset at the proof edge is still the resume; just after it is not proven.
        assert_eq!(reading_at(2_000, 0), ResumeReading::Proven);
        assert_eq!(reading_at(2_001, 0), ResumeReading::AwaitingIdle);
        // A reset five seconds after resume is active until the first idle transition.
        assert_eq!(reading_at(5_000, 50), ResumeReading::AwaitingIdle);
    }

    #[test]
    fn sampled_reads_keep_the_first_idle_bound_after_input_past_the_proof_window() {
        let mut tracker = ResumeTracker::default();
        tracker.observe_prepare_for_sleep(false, Some(Duration::from_secs(1_000)));
        assert_eq!(tracker.idle_threshold_ms(), POST_RESUME_IDLE_MS);
        // Wake reset at 5 s: active, the first idle transition still ahead.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_005), 0),
            ResumeReading::AwaitingIdle
        );
        // Input at 35 s, past the old window: the bound still applies.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_040), 0),
            ResumeReading::AwaitingIdle
        );
        // Sixty seconds after that input: the first idle transition.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_100), 60_000),
            ResumeReading::Idle
        );
        // Idle holds until input, and the counter still shows no input since.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_200), 160_000),
            ResumeReading::Idle
        );
        // Input after that transition: the five-minute rule again.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_300), 1_000),
            ResumeReading::Ordinary
        );
        assert_eq!(tracker.idle_threshold_ms(), USER_ACTIVE_IDLE_THRESHOLD_MS);
    }

    #[test]
    fn a_delayed_wake_reset_after_a_proven_idle_uses_the_five_minute_rule() {
        let mut tracker = ResumeTracker::default();
        tracker.observe_prepare_for_sleep(false, Some(Duration::from_secs(1_000)));
        // The counter untouched since before the notice reads proven at 1 s.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_001), 1_001_000),
            ResumeReading::Proven
        );
        // Mutter's wake reset at 5 s after a proven idle is read by the normal
        // rule: active, with the five-minute threshold.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_005), 0),
            ResumeReading::Ordinary
        );
        assert_eq!(tracker.idle_threshold_ms(), USER_ACTIVE_IDLE_THRESHOLD_MS);
        // 60 s of quiet does not flip it: this is the accepted cost of the ruling.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_065), 60_000),
            ResumeReading::Ordinary
        );
        // Five minutes of quiet: the normal rule reads idle (the caller's
        // threshold check sees idle time at the five-minute mark).
        assert_eq!(
            tracker.reading(Duration::from_secs(1_305), 300_000),
            ResumeReading::Ordinary
        );
    }

    #[test]
    fn real_input_long_after_a_proven_idle_uses_the_five_minute_rule() {
        let mut tracker = ResumeTracker::default();
        tracker.observe_prepare_for_sleep(false, Some(Duration::from_secs(1_000)));
        assert_eq!(
            tracker.reading(Duration::from_secs(1_001), 1_001_000),
            ResumeReading::Proven
        );
        // Still idle at 10 minutes: the counter shows no input since the notice,
        // so the proven idle holds.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_600), 600_000),
            ResumeReading::Proven
        );
        // Input 600 s after the notice: active under the normal rule.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_601), 0),
            ResumeReading::Ordinary
        );
        // Quiet for 61 s after that input: still active, not idle at 60 s.
        assert_eq!(
            tracker.reading(Duration::from_secs(1_662), 61_000),
            ResumeReading::Ordinary
        );
        assert_eq!(tracker.idle_threshold_ms(), USER_ACTIVE_IDLE_THRESHOLD_MS);
    }

    #[test]
    fn input_before_the_first_post_resume_read_still_counts_as_activity() {
        let mut tracker = ResumeTracker::default();
        tracker.observe_prepare_for_sleep(false, Some(Duration::from_secs(1_000)));
        let resume = tracker.reading(Duration::from_secs(1_060), 6_000);
        assert_eq!(resume, ResumeReading::AwaitingIdle);
        let session = classify_session(
            Some("wayland"),
            Some(true),
            Some(false),
            Some(6_000),
            resume,
        );
        assert_eq!(session.activity, SessionActivity::Active);
        assert_eq!(session.source, UserActivitySource::IdleMonitor);
    }

    #[test]
    fn synchronized_resume_read_processes_a_queued_notice_first() {
        let tracker = Mutex::new(ResumeTracker::default());
        let queued = Mutex::new(std::collections::VecDeque::from([(
            false,
            Some(Duration::ZERO),
        )]));
        assert_eq!(
            tracker
                .lock()
                .unwrap()
                .reading(Duration::from_secs(8), 8_000),
            ResumeReading::Ordinary
        );

        let resume = synchronized_resume_reading(
            || {
                let mut tracker = tracker.lock().unwrap();
                for (starting, monotonic) in queued.lock().unwrap().drain(..) {
                    tracker.observe_prepare_for_sleep(starting, monotonic);
                }
                Ok(())
            },
            || Some(Duration::from_secs(8)),
            8_000,
            &tracker,
        );
        assert_eq!(resume, ResumeReading::Proven);
        let activity = classify_session(
            Some("wayland"),
            Some(true),
            Some(false),
            Some(8_000),
            resume,
        );
        assert_eq!(activity.activity, SessionActivity::Inactive);
        assert_eq!(activity.source, UserActivitySource::ResumeGrace);
    }

    #[test]
    fn failed_resume_timestamp_or_barrier_makes_evidence_unavailable() {
        let tracker = Mutex::new(ResumeTracker::default());
        tracker
            .lock()
            .unwrap()
            .observe_prepare_for_sleep(false, None);
        assert_eq!(
            tracker
                .lock()
                .unwrap()
                .reading(Duration::from_secs(8), 8_000),
            ResumeReading::Unknown
        );

        let tracker = Mutex::new(ResumeTracker::default());
        assert_eq!(
            synchronized_resume_reading(
                || Err(Error::new("barrier failed")),
                || Some(Duration::from_secs(8)),
                8_000,
                &tracker,
            ),
            ResumeReading::Unknown
        );
        assert_eq!(
            synchronized_resume_reading(|| Ok(()), || None, 8_000, &tracker),
            ResumeReading::Unknown
        );
    }

    #[test]
    fn active_session_without_idle_monitor_is_unknown() {
        struct FakeLogind {
            sessions: Vec<Option<ObservedSession>>,
            idle_time_ms: Option<u64>,
            resume: ResumeReading,
        }
        impl PowerBackend for FakeLogind {
            fn perform(&self, _action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
                Ok(Box::new(Settled))
            }
            fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
                Err(Error::new("unused"))
            }
            fn user_activity(&self) -> UserActivity {
                evaluate_user_activity(&self.sessions, || (self.idle_time_ms, self.resume))
            }
        }

        let gnome_session = |locked: bool| {
            Some(ObservedSession {
                session_type: Some("wayland".to_owned()),
                active: Some(true),
                locked_hint: Some(locked),
                own_user: true,
            })
        };

        let old_input = FakeLogind {
            sessions: vec![gnome_session(false)],
            idle_time_ms: Some(USER_ACTIVE_IDLE_THRESHOLD_MS),
            resume: ResumeReading::Ordinary,
        };
        assert_eq!(old_input.user_activity().user_active, Some(false));
        assert_eq!(
            old_input.user_activity().source,
            UserActivitySource::IdleMonitor
        );

        let recent_input = FakeLogind {
            sessions: vec![gnome_session(false)],
            idle_time_ms: Some(16_870),
            resume: ResumeReading::Ordinary,
        };
        assert_eq!(recent_input.user_activity().user_active, Some(true));

        let locked = FakeLogind {
            sessions: vec![gnome_session(true)],
            idle_time_ms: Some(1_000),
            resume: ResumeReading::Ordinary,
        };
        assert_eq!(locked.user_activity().user_active, Some(false));
        assert_eq!(locked.user_activity().source, UserActivitySource::Logind);

        let no_monitor = FakeLogind {
            sessions: vec![gnome_session(false)],
            idle_time_ms: None,
            resume: ResumeReading::Ordinary,
        };
        assert_eq!(no_monitor.user_activity(), UserActivity::unknown());

        let failed_read = FakeLogind {
            sessions: vec![None],
            idle_time_ms: Some(1_000),
            resume: ResumeReading::Ordinary,
        };
        assert_eq!(failed_read.user_activity(), UserActivity::unknown());
    }
}
