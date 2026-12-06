//! Handing idle suspend back to the desktop when the last keep-awake lock
//! drops.
//!
//! logind does not retry an automatic idle suspend that a `sleep:idle` block
//! inhibitor refused: the desktop waits for the user to become active and idle
//! again (docs/knowledge/machines.md, "Keeping awake"). So while barged holds
//! its per-run or post-run lock the machine rightly stays awake, and once it
//! releases the last one it must suspend the machine itself instead of leaving
//! the desktop with a refused attempt nobody repeats.
//!
//! The hand-back runs through the ordinary power countdown, so `barge machine
//! status`, the app and `barge machine cancel` see it like any other request,
//! and it keeps watching the desk, inhibitors and work for as long as that
//! countdown runs: a returning user, a client hold, a game or new work cancels
//! it before it fires. It only starts when the desk has been idle for the
//! configured time (the operator's value, else the desktop's own policy, else
//! 15 minutes), no other application holds a blocking sleep or idle inhibitor,
//! and no run, service run or presence hold is active.
//!
//! Linux only: on macOS barged takes no sleep assertion, so there is nothing to
//! hand back.

use std::fmt;
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge_machine::{Pending, PowerActionKind};

use crate::config::{PresenceConfig, DEFAULT_IDLE_SUSPEND_AFTER_S};
use crate::power::{Clock, LastCheck, PowerController, SleepNotices};
use crate::presence::{self, DeskReading, DesktopPolicy, PresenceReading};

/// How long the hand-back's countdown runs before logind is asked to suspend.
/// The countdown is what makes the action visible to `barge machine status`,
/// the app and `barge machine cancel`, and it is the window in which the
/// hand-back keeps watching for a reason to cancel.
const HANDBACK_COUNTDOWN_S: u32 = 60;

/// How often the hand-back re-reads the desk, inhibitors and work while it
/// waits for the idle threshold.
const RECHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How often the hand-back re-reads them while its countdown runs.
const COUNTDOWN_RECHECK: Duration = Duration::from_secs(5);

/// How much further the wall clock than the monotonic clock may move between
/// two readings before the hand-back treats it as a sleep. No wait is longer
/// than [`RECHECK_INTERVAL`], so this only catches a real suspend.
const SLEEP_GAP_SLACK: Duration = Duration::from_secs(120);

/// Classify what the backend reports about foreign inhibitors.
fn classify_foreign_inhibitor(reported: Option<crate::Result<bool>>) -> ForeignInhibitor {
    match reported {
        None => ForeignInhibitor::Unavailable,
        Some(Ok(true)) => ForeignInhibitor::Present,
        Some(Ok(false)) => ForeignInhibitor::None,
        Some(Err(_)) => ForeignInhibitor::Unreadable,
    }
}

/// The work that keeps the machine awake in its own right, whatever the desk
/// is doing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Work {
    /// Runs accepted and not yet finished.
    pub runs: usize,
    /// Service runs accepted and not yet finished.
    pub services: usize,
    /// Client presence holds, which stand in for an active user.
    pub presence_holds: usize,
}

/// What logind says about other applications' inhibitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForeignInhibitor {
    /// No other application holds a blocking sleep or idle inhibitor.
    None,
    /// Another application holds one and keeps the machine awake in its own
    /// right.
    Present,
    /// This build cannot list inhibitors.
    Unavailable,
    /// logind could not be read, which might hide a game or a stream.
    Unreadable,
}

/// Everything one reading of the hand-back decides on. Plain data so the
/// decision is a function of it and tests never wait on a real clock.
#[derive(Debug, Clone, Copy)]
struct Conditions {
    now_unix_ms: u64,
    /// The threshold in force: the operator's value, else the desktop's own
    /// policy, else the default. Zero disables the hand-back.
    threshold_s: u64,
    desk: DeskReading,
    foreign_inhibitor: ForeignInhibitor,
    work: Work,
    power_pending: bool,
}

/// What the hand-back does with one reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    /// The desk has been idle for the threshold and nothing else objects.
    Suspend,
    /// The desk is idle but not for the threshold yet. Look again at this
    /// moment, unless the user returns or work starts first.
    Wait {
        check_at_unix_ms: u64,
    },
    Decline(Reason),
}

/// Why the hand-back did not suspend, or cancelled a countdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Disabled,
    DeskActive,
    DeskUnknown,
    DeskIdleNotLongEnough,
    InhibitorsUnavailable,
    InhibitorsUnreadable,
    ForeignInhibitor,
    RunActive,
    ServiceActive,
    PresenceHeld,
    PowerPending,
    MachineSlept,
    SleepUnwatched,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "the desktop's idle suspend is disabled",
            Self::DeskActive => "the desk is active",
            Self::DeskUnknown => "the desk state is unknown",
            Self::DeskIdleNotLongEnough => "the desk has not been idle long enough",
            Self::InhibitorsUnavailable => "this build cannot list inhibitors",
            Self::InhibitorsUnreadable => "logind's inhibitors could not be read",
            Self::ForeignInhibitor => "another application holds a sleep or idle inhibitor",
            Self::RunActive => "a run is active",
            Self::ServiceActive => "a service run is active",
            Self::PresenceHeld => "a client presence hold is active",
            Self::PowerPending => "a power action is already counting down",
            Self::MachineSlept => "the machine slept while the hand-back waited",
            Self::SleepUnwatched => "the machine's sleep notices are unavailable",
        })
    }
}

impl Conditions {
    fn decide(&self) -> Decision {
        if self.threshold_s == 0 {
            return Decision::Decline(Reason::Disabled);
        }
        if self.work.runs > 0 {
            return Decision::Decline(Reason::RunActive);
        }
        if self.work.services > 0 {
            return Decision::Decline(Reason::ServiceActive);
        }
        if self.work.presence_holds > 0 {
            return Decision::Decline(Reason::PresenceHeld);
        }
        if self.power_pending {
            return Decision::Decline(Reason::PowerPending);
        }
        let since_unix_ms = match self.desk {
            DeskReading::Active => return Decision::Decline(Reason::DeskActive),
            DeskReading::Unknown => return Decision::Decline(Reason::DeskUnknown),
            DeskReading::Idle { since_unix_ms } => since_unix_ms,
        };
        match self.foreign_inhibitor {
            ForeignInhibitor::Unavailable => {
                return Decision::Decline(Reason::InhibitorsUnavailable)
            }
            ForeignInhibitor::Unreadable => return Decision::Decline(Reason::InhibitorsUnreadable),
            ForeignInhibitor::Present => return Decision::Decline(Reason::ForeignInhibitor),
            ForeignInhibitor::None => {}
        }
        let check_at_unix_ms = since_unix_ms.saturating_add(self.threshold_s.saturating_mul(1000));
        if self.now_unix_ms < check_at_unix_ms {
            Decision::Wait { check_at_unix_ms }
        } else {
            Decision::Suspend
        }
    }
}

/// Where the desk state comes from.
trait DeskSource: Send + Sync {
    /// The desk reading at `now_unix_ms`.
    fn read(&self, now_unix_ms: u64) -> PresenceReading;

    /// Forget an idle observation that belonged to an earlier hand-back, so a
    /// release never reuses an idle timestamp from before unobserved activity.
    fn reset(&self);
}

/// Reads the desk from the configured presence files, or from logind and the
/// desktop's own policy when no presence directory is configured (a
/// workstation unit).
struct SystemDesk {
    presence: Option<PresenceConfig>,
    power: PowerController,
    policy: Option<Arc<dyn DesktopPolicy>>,
    /// When this daemon first saw the desk idle, for a source that reports the
    /// idle state without its transition time. A logind reading is already a
    /// threshold crossing, so the wait still starts at its first sighting.
    seen_idle_at_unix_ms: Mutex<Option<u64>>,
}

impl DeskSource for SystemDesk {
    fn read(&self, now_unix_ms: u64) -> PresenceReading {
        if let Some(presence) = &self.presence {
            return presence::read_presence_desk(&presence.dir, now_unix_ms, presence.max_age_s);
        }
        let desk = match self.power.user_activity().user_active {
            Some(true) => {
                *lock(&self.seen_idle_at_unix_ms) = None;
                DeskReading::Active
            }
            Some(false) => {
                let mut seen = lock(&self.seen_idle_at_unix_ms);
                DeskReading::Idle {
                    since_unix_ms: *seen.get_or_insert(now_unix_ms),
                }
            }
            None => DeskReading::Unknown,
        };
        PresenceReading {
            desk,
            idle_suspend_after_s: self
                .policy
                .as_ref()
                .and_then(|policy| policy.idle_suspend_after_s()),
        }
    }

    fn reset(&self) {
        *lock(&self.seen_idle_at_unix_ms) = None;
    }
}

/// Settings the daemon hands the thread once; everything that changes while it
/// runs is read again on each step.
pub(crate) struct HandbackSettings {
    /// Desktop presence files, when the install publishes them.
    pub presence: Option<PresenceConfig>,
    /// The operator's explicit `power.idle_suspend_after_s`. `None` follows
    /// the desktop's own idle-suspend policy, then the default.
    pub explicit_threshold_s: Option<u64>,
    /// Reads the desktop's policy where presence files do not (a workstation
    /// unit).
    pub policy: Option<Arc<dyn DesktopPolicy>>,
    /// Runs, service runs and client presence holds, read fresh each time.
    pub work: Arc<dyn Fn(u64) -> Work + Send + Sync>,
    /// Serializes the sleep request against run admission, so no run can be
    /// admitted between reading the work and scheduling the sleep.
    pub admission: Arc<Mutex<()>>,
}

/// What one step of the hand-back did.
enum Step {
    /// The desk is idle but not for the threshold yet.
    Wait { check_at_unix_ms: u64 },
    /// A sleep countdown is running; keep watching it.
    Scheduled(Pending),
    /// Nothing to do for this release, for this reason.
    Declined(Reason),
    /// The backend refused the sleep request; another countdown may own it.
    Refused,
}

/// What watching a scheduled countdown found.
enum Countdown {
    /// Still ours, and the conditions still allow it.
    Running,
    /// A condition no longer holds: stop our countdown.
    Cancel(Reason),
    /// Not ours any more, or due to fire: stop watching.
    Ended,
}

/// Thread control, kept apart from the step so a new release or a shutdown
/// interrupts a wait instead of being seen after it.
enum Event {
    /// barged released its last keep-awake lock.
    Released,
    /// The daemon is stopping; do not suspend.
    Stop,
}

/// The daemon-side hand-back: a thread that waits for a release event and then
/// step by step decides whether to suspend the machine.
pub(crate) struct Handback {
    events: mpsc::Sender<Event>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl fmt::Debug for Handback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handback").finish_non_exhaustive()
    }
}

impl Handback {
    /// Start the hand-back thread, or `None` when it is disabled or this build
    /// cannot perform power actions.
    pub(crate) fn start(
        clock: Arc<dyn Clock>,
        power: PowerController,
        settings: HandbackSettings,
    ) -> Option<Self> {
        let HandbackSettings {
            presence,
            explicit_threshold_s,
            policy,
            work,
            admission,
        } = settings;
        if explicit_threshold_s == Some(0) || !power.supported() {
            return None;
        }
        let (events, receiver) = mpsc::channel();
        let worker = Worker {
            clock,
            power: power.clone(),
            desk: Arc::new(SystemDesk {
                presence,
                power,
                policy,
                seen_idle_at_unix_ms: Mutex::new(None),
            }),
            explicit_threshold_s,
            work,
            admission,
            sleep_notices: Arc::new(crate::power::sleep_notices),
            last: Arc::new(Mutex::new(None)),
        };
        let spawned = thread::Builder::new()
            .name("barged-idle-handback".to_string())
            .spawn(move || worker.run(receiver));
        match spawned {
            Ok(join) => Some(Self {
                events,
                join: Mutex::new(Some(join)),
            }),
            Err(error) => {
                eprintln!("barged: cannot start the idle-suspend hand-back: {error}");
                None
            }
        }
    }

    /// A callback the keep-awake locks call when they release.
    pub(crate) fn release_notifier(&self) -> Arc<dyn Fn() + Send + Sync> {
        let events = self.events.clone();
        Arc::new(move || {
            let _ = events.send(Event::Released);
        })
    }

    /// Stop the thread. It never suspends or cancels after this returns.
    pub(crate) fn stop(&self) {
        let _ = self.events.send(Event::Stop);
        if let Some(join) = lock(&self.join).take() {
            if join.join().is_err() {
                eprintln!("barged: the idle-suspend hand-back panicked");
            }
        }
    }
}

struct Worker {
    clock: Arc<dyn Clock>,
    power: PowerController,
    desk: Arc<dyn DeskSource>,
    explicit_threshold_s: Option<u64>,
    work: Arc<dyn Fn(u64) -> Work + Send + Sync>,
    admission: Arc<Mutex<()>>,
    /// Sleep notices seen by the daemon, so even a short sleep is visible.
    sleep_notices: Arc<dyn Fn() -> Option<SleepNotices> + Send + Sync>,
    /// The last reading's two clocks and sleep notice count, so a sleep between
    /// readings is visible. Shared with the countdown's last check.
    last: Arc<Mutex<Option<Sample>>>,
}

/// One reading of both clocks and of logind's sleep notices. The wall clock
/// jumps across a sleep and the monotonic clock does not; the notice count
/// moves for a sleep of any length. Together they tell a wait that spanned a
/// sleep apart from one that did not.
struct Sample {
    wall_unix_ms: u64,
    monotonic: Instant,
    sleep_notices: Option<SleepNotices>,
}

impl Worker {
    fn run(&self, events: mpsc::Receiver<Event>) {
        loop {
            match events.recv() {
                Ok(Event::Released) => self.begin_watch(),
                Ok(Event::Stop) | Err(_) => return,
            }
            loop {
                match self.step() {
                    Step::Wait { check_at_unix_ms } => {
                        let now = self.clock.now_unix_ms();
                        let wait =
                            Duration::from_millis(check_at_unix_ms.saturating_sub(now).max(1))
                                .min(RECHECK_INTERVAL);
                        match events.recv_timeout(wait) {
                            Ok(Event::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                            Ok(Event::Released) => self.begin_watch(),
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    Step::Scheduled(pending) => {
                        if self.watch_countdown(&events, pending) {
                            continue;
                        }
                        break;
                    }
                    Step::Declined(reason) => {
                        eprintln!("barged: idle suspend hand-back declined: {reason}");
                        break;
                    }
                    Step::Refused => break,
                }
            }
        }
    }

    /// Start a fresh hand-back: forget the previous watch's idle observation so
    /// activity nobody sampled in between cannot be resumed from a stale
    /// timestamp.
    fn begin_watch(&self) {
        self.desk.reset();
        *lock(&self.last) = None;
    }

    /// Watch our countdown until it fires, is replaced, or something argues
    /// against it. `true` means a new release arrived and the watch restarts.
    fn watch_countdown(&self, events: &mpsc::Receiver<Event>, pending: Pending) -> bool {
        loop {
            match self.countdown_once(pending) {
                Countdown::Running => {}
                Countdown::Ended => return false,
                Countdown::Cancel(reason) => {
                    if self.power.cancel_if(pending) {
                        eprintln!("barged: idle suspend hand-back cancelled: {reason}");
                    } else {
                        eprintln!(
                            "barged: idle suspend hand-back could not cancel its sleep: {reason}; it is already firing"
                        );
                    }
                    return false;
                }
            }
            match events.recv_timeout(COUNTDOWN_RECHECK) {
                Ok(Event::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
                Ok(Event::Released) => {
                    self.begin_watch();
                    return true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Re-read everything the hand-back decided on while its countdown runs.
    fn countdown_once(&self, pending: Pending) -> Countdown {
        let now_unix_ms = self.clock.now_unix_ms();
        if now_unix_ms >= pending.deadline_unix_ms || self.power.pending() != Some(pending) {
            return Countdown::Ended;
        }
        match self.continuity(now_unix_ms, self.clock.now_monotonic()) {
            Continuity::Held => {}
            Continuity::Slept => return Countdown::Cancel(Reason::MachineSlept),
            Continuity::Unwatched => return Countdown::Cancel(Reason::SleepUnwatched),
        }
        match self.conditions(now_unix_ms, false).decide() {
            Decision::Suspend => Countdown::Running,
            // The desk must stay idle for the threshold until the countdown
            // fires; an idle period that restarted takes the sleep back.
            Decision::Wait { .. } => Countdown::Cancel(Reason::DeskIdleNotLongEnough),
            Decision::Decline(reason) => Countdown::Cancel(reason),
        }
    }

    /// Read everything the hand-back decides on, and suspend the machine when
    /// the reading allows it.
    fn step(&self) -> Step {
        let now_unix_ms = self.clock.now_unix_ms();
        match self.continuity(now_unix_ms, self.clock.now_monotonic()) {
            Continuity::Held => {}
            Continuity::Slept => return Step::Declined(Reason::MachineSlept),
            Continuity::Unwatched => return Step::Declined(Reason::SleepUnwatched),
        }
        let conditions = self.conditions(now_unix_ms, true);
        match conditions.decide() {
            Decision::Suspend => self.schedule(&conditions),
            Decision::Wait { check_at_unix_ms } => Step::Wait { check_at_unix_ms },
            Decision::Decline(reason) => Step::Declined(reason),
        }
    }

    fn conditions(&self, now_unix_ms: u64, power_pending: bool) -> Conditions {
        let reading = self.desk.read(now_unix_ms);
        Conditions {
            now_unix_ms,
            threshold_s: self.threshold_s(&reading),
            desk: reading.desk,
            foreign_inhibitor: classify_foreign_inhibitor(self.power.foreign_sleep_block()),
            work: (self.work)(now_unix_ms),
            power_pending: power_pending && self.power.pending().is_some(),
        }
    }

    /// The threshold in force: the operator's explicit value, else the
    /// desktop's own idle-suspend policy, else the default.
    fn threshold_s(&self, reading: &PresenceReading) -> u64 {
        self.explicit_threshold_s.unwrap_or_else(|| {
            reading
                .idle_suspend_after_s
                .unwrap_or(DEFAULT_IDLE_SUSPEND_AFTER_S)
        })
    }

    /// Request the sleep countdown. The work and countdown are read again
    /// under the admission gate, so a run admitted after the first reading
    /// cannot be slept under. Only cheap reads happen under it: the desk,
    /// inhibitor and presence-file reads are already in `conditions`.
    fn schedule(&self, conditions: &Conditions) -> Step {
        let _gate = lock(&self.admission);
        let now_unix_ms = self.clock.now_unix_ms();
        let mut gated = *conditions;
        gated.now_unix_ms = now_unix_ms;
        gated.work = (self.work)(now_unix_ms);
        gated.power_pending = self.power.pending().is_some();
        match gated.decide() {
            Decision::Suspend => {}
            Decision::Wait { check_at_unix_ms } => return Step::Wait { check_at_unix_ms },
            Decision::Decline(reason) => return Step::Declined(reason),
        }
        let since_unix_ms = match gated.desk {
            DeskReading::Idle { since_unix_ms } => since_unix_ms,
            DeskReading::Active | DeskReading::Unknown => now_unix_ms,
        };
        let idle_s = now_unix_ms.saturating_sub(since_unix_ms) / 1000;
        match self.power.request_handback(
            PowerActionKind::Sleep,
            HANDBACK_COUNTDOWN_S,
            self.fire_check(),
        ) {
            Ok(pending) => {
                eprintln!(
                    "barged: the keep-awake lock is released and the desk has been idle for {idle_s}s; sleeping in {HANDBACK_COUNTDOWN_S}s (cancel with POST /v1/power/cancel)"
                );
                Step::Scheduled(pending)
            }
            Err(error) => {
                // Losing a race to another countdown needs no retry: that
                // countdown acts on the machine anyway.
                eprintln!("barged: idle suspend hand-back could not request a sleep: {error}");
                Step::Refused
            }
        }
    }

    /// What the sleep notices and clocks say about a sleep since the previous
    /// reading.
    fn continuity(&self, now_unix_ms: u64, monotonic: Instant) -> Continuity {
        sleep_continuity(&self.last, now_unix_ms, monotonic, (self.sleep_notices)())
    }

    /// The check that runs immediately before the countdown's action, so a
    /// condition that changed after the last five-second sample still
    /// withdraws the sleep before logind is asked.
    fn fire_check(&self) -> LastCheck {
        let clock = Arc::clone(&self.clock);
        let backend = self.power.backend();
        let desk = Arc::clone(&self.desk);
        let work = Arc::clone(&self.work);
        let last = Arc::clone(&self.last);
        let sleep_notices = Arc::clone(&self.sleep_notices);
        let explicit_threshold_s = self.explicit_threshold_s;
        Arc::new(move || {
            let now_unix_ms = clock.now_unix_ms();
            match sleep_continuity(&last, now_unix_ms, clock.now_monotonic(), sleep_notices()) {
                Continuity::Held => {}
                Continuity::Slept => return Err(Reason::MachineSlept.to_string()),
                Continuity::Unwatched => return Err(Reason::SleepUnwatched.to_string()),
            }
            let reading = desk.read(now_unix_ms);
            let conditions = Conditions {
                now_unix_ms,
                threshold_s: explicit_threshold_s.unwrap_or_else(|| {
                    reading
                        .idle_suspend_after_s
                        .unwrap_or(DEFAULT_IDLE_SUSPEND_AFTER_S)
                }),
                desk: reading.desk,
                foreign_inhibitor: classify_foreign_inhibitor(backend.foreign_sleep_block()),
                work: work(now_unix_ms),
                power_pending: false,
            };
            match conditions.decide() {
                Decision::Suspend => Ok(()),
                Decision::Wait { .. } => Err(Reason::DeskIdleNotLongEnough.to_string()),
                Decision::Decline(reason) => Err(reason.to_string()),
            }
        })
    }
}

/// What two readings say about a sleep in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Continuity {
    /// The machine did not sleep, as far as the daemon can tell.
    Held,
    /// The machine slept: logind said so, or the wall clock moved much further
    /// than the monotonic one.
    Slept,
    /// Continuity cannot be established: the platform has no sleep notices, or
    /// the subscription failed or ended.
    Unwatched,
}

/// Observe a sleep between this reading and the previous one.
///
/// Acting on a wait that spanned a sleep would suspend the machine straight
/// back after a resume, so it ends the hand-back instead. logind's notices
/// catch a sleep of any length; a new subscription generation catches a loss
/// and reconnection that happened between readings; the clock gap is an
/// additional signal that needs a sleep longer than [`SLEEP_GAP_SLACK`]. When
/// the notice stream is unavailable the caller must not act at all, so a short
/// sleep during the outage cannot slip through.
fn sleep_continuity(
    last: &Mutex<Option<Sample>>,
    now_unix_ms: u64,
    monotonic: Instant,
    sleep_notices: Option<SleepNotices>,
) -> Continuity {
    let mut last = lock(last);
    let previous = last.as_ref();
    let continuity = match sleep_notices {
        None => Continuity::Unwatched,
        Some(current) => {
            // A new notice, or a replaced subscription: either way continuity
            // was broken, and a replaced stream hides a sleep in the gap.
            let noticed = previous
                .and_then(|last| last.sleep_notices)
                .is_some_and(|previous| previous != current);
            let gap = previous.is_some_and(|last| {
                let wall = u128::from(now_unix_ms.saturating_sub(last.wall_unix_ms));
                let steady = monotonic
                    .saturating_duration_since(last.monotonic)
                    .as_millis();
                steady + SLEEP_GAP_SLACK.as_millis() < wall
            });
            if noticed || gap {
                Continuity::Slept
            } else {
                Continuity::Held
            }
        }
    };
    *last = Some(Sample {
        wall_unix_ms: now_unix_ms,
        monotonic,
        sleep_notices,
    });
    continuity
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use barge_machine::PowerActionKind;

    use crate::power::{IdleInhibitor, PowerBackend, PowerTransition, Settled};
    use crate::{Error, Result};

    #[derive(Debug)]
    struct FakeClock {
        wall_ms: AtomicU64,
        monotonic_ms: AtomicU64,
        start: Instant,
    }

    impl FakeClock {
        fn new(now_ms: u64) -> Self {
            Self {
                wall_ms: AtomicU64::new(now_ms),
                monotonic_ms: AtomicU64::new(0),
                start: Instant::now(),
            }
        }

        /// Advance both clocks, as ordinary elapsed time does.
        fn advance(&self, delta_ms: u64) {
            self.wall_ms.fetch_add(delta_ms, Ordering::SeqCst);
            self.monotonic_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }

        /// Advance only the wall clock, as a sleep does.
        fn sleep(&self, delta_ms: u64) {
            self.wall_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }

        fn set(&self, now_ms: u64) {
            self.wall_ms.store(now_ms, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_unix_ms(&self) -> u64 {
            self.wall_ms.load(Ordering::SeqCst)
        }

        fn now_monotonic(&self) -> Instant {
            self.start + Duration::from_millis(self.monotonic_ms.load(Ordering::SeqCst))
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Foreign {
        Unavailable,
        Readable(bool),
        Unreadable,
    }

    #[derive(Debug)]
    struct FakePower {
        foreign: Arc<Mutex<Foreign>>,
        performed: Arc<AtomicUsize>,
    }

    impl PowerBackend for FakePower {
        fn perform(&self, _action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            self.performed.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Settled))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("the fake hand-back takes no lock"))
        }

        fn foreign_sleep_block(&self) -> Option<Result<bool>> {
            match *lock(&self.foreign) {
                Foreign::Unavailable => None,
                Foreign::Readable(blocked) => Some(Ok(blocked)),
                Foreign::Unreadable => Some(Err(Error::new("logind unavailable"))),
            }
        }

        fn user_active(&self) -> Option<bool> {
            Some(false)
        }
    }

    #[derive(Debug)]
    struct FakeDesk {
        reading: Mutex<PresenceReading>,
        resets: AtomicUsize,
    }

    impl FakeDesk {
        fn set(&self, reading: PresenceReading) {
            *lock(&self.reading) = reading;
        }
    }

    impl DeskSource for FakeDesk {
        fn read(&self, _now_unix_ms: u64) -> PresenceReading {
            *lock(&self.reading)
        }

        fn reset(&self) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn reading(desk: DeskReading, policy: Option<u64>) -> PresenceReading {
        PresenceReading {
            desk,
            idle_suspend_after_s: policy,
        }
    }

    fn idle_since(since_unix_ms: u64) -> PresenceReading {
        reading(DeskReading::Idle { since_unix_ms }, None)
    }

    struct Fixture {
        worker: Worker,
        desk: Arc<FakeDesk>,
        clock: Arc<FakeClock>,
        power: PowerController,
        foreign: Arc<Mutex<Foreign>>,
        work: Arc<Mutex<Work>>,
        performed: Arc<AtomicUsize>,
        notices: Arc<AtomicU64>,
        generation: Arc<AtomicU64>,
        notices_available: Arc<AtomicBool>,
    }

    fn fixture(
        now_ms: u64,
        reading: PresenceReading,
        explicit_threshold_s: Option<u64>,
    ) -> Fixture {
        build(
            reading,
            explicit_threshold_s,
            Foreign::Readable(false),
            None,
        )
        .at(now_ms)
    }

    fn build(
        reading: PresenceReading,
        explicit_threshold_s: Option<u64>,
        foreign: Foreign,
        work: Option<Arc<dyn Fn(u64) -> Work + Send + Sync>>,
    ) -> Fixture {
        let clock = Arc::new(FakeClock::new(0));
        let foreign = Arc::new(Mutex::new(foreign));
        let performed = Arc::new(AtomicUsize::new(0));
        let power = PowerController::new(
            Arc::new(FakePower {
                foreign: Arc::clone(&foreign),
                performed: Arc::clone(&performed),
            }),
            clock.clone(),
        );
        let desk = Arc::new(FakeDesk {
            reading: Mutex::new(reading),
            resets: AtomicUsize::new(0),
        });
        let notices = Arc::new(AtomicU64::new(0));
        let notices_source = Arc::clone(&notices);
        let generation = Arc::new(AtomicU64::new(0));
        let generation_source = Arc::clone(&generation);
        let notices_available = Arc::new(AtomicBool::new(true));
        let availability = Arc::clone(&notices_available);
        let work_state = Arc::new(Mutex::new(Work::default()));
        let work_source: Arc<dyn Fn(u64) -> Work + Send + Sync> = match work {
            Some(source) => source,
            None => {
                let work = Arc::clone(&work_state);
                Arc::new(move |_now| *lock(&work))
            }
        };
        Fixture {
            worker: Worker {
                clock: clock.clone(),
                power: power.clone(),
                desk: Arc::clone(&desk) as Arc<dyn DeskSource>,
                explicit_threshold_s,
                work: work_source,
                admission: Arc::new(Mutex::new(())),
                sleep_notices: Arc::new(move || {
                    availability.load(Ordering::SeqCst).then(|| SleepNotices {
                        generation: generation_source.load(Ordering::SeqCst),
                        count: notices_source.load(Ordering::SeqCst),
                    })
                }),
                last: Arc::new(Mutex::new(None)),
            },
            desk,
            clock,
            power,
            foreign,
            work: work_state,
            performed,
            notices,
            generation,
            notices_available,
        }
    }

    impl Fixture {
        fn at(self, now_ms: u64) -> Self {
            self.clock.set(now_ms);
            self
        }

        fn set_work(&self, work: Work) {
            *lock(&self.work) = work;
        }

        fn note_sleep(&self) {
            self.notices.fetch_add(1, Ordering::SeqCst);
        }

        /// The logind notice subscription failed or ended.
        fn lose_sleep_notices(&self) {
            self.notices_available.store(false, Ordering::SeqCst);
        }

        /// A later call replaced the lost subscription. The notice count can
        /// look unchanged; the generation cannot.
        fn replace_notice_subscription(&self) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }

        fn set_foreign(&self, foreign: Foreign) {
            *lock(&self.foreign) = foreign;
        }

        fn user_returns(&self) {
            self.desk.set(reading(DeskReading::Active, None));
        }

        fn performed(&self) -> usize {
            self.performed.load(Ordering::SeqCst)
        }

        fn pending_sleep(&self) -> Option<Pending> {
            self.power
                .pending()
                .filter(|pending| pending.action == PowerActionKind::Sleep)
        }

        fn schedule(&self) -> Pending {
            match self.worker.step() {
                Step::Scheduled(pending) => pending,
                _ => panic!("expected the hand-back to schedule a sleep"),
            }
        }
    }

    fn wait_at(step: Step) -> Option<u64> {
        match step {
            Step::Wait { check_at_unix_ms } => Some(check_at_unix_ms),
            Step::Scheduled(_) | Step::Declined(_) | Step::Refused => None,
        }
    }

    #[test]
    fn an_idle_desk_past_the_threshold_suspends_and_keeps_watching_the_countdown() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();
        assert_eq!(
            pending.deadline_unix_ms,
            1_100_000 + u64::from(HANDBACK_COUNTDOWN_S) * 1000
        );
        assert_eq!(fixture.pending_sleep(), Some(pending));

        // Nothing changes, so the countdown keeps its course.
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Running
        ));
        assert_eq!(fixture.pending_sleep(), Some(pending));
    }

    #[test]
    fn a_returning_user_during_the_countdown_cancels_the_sleep() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();

        fixture.user_returns();
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Cancel(Reason::DeskActive)
        ));
        assert!(fixture.power.cancel_if(pending));
        assert_eq!(fixture.pending_sleep(), None);

        // The cancelled sleep never reaches logind.
        fixture.clock.advance(60_000);
        assert_eq!(fixture.power.fire_due(), None);
    }

    #[test]
    fn new_work_during_the_countdown_cancels_it() {
        for (work, expected) in [
            (
                Work {
                    presence_holds: 1,
                    ..Work::default()
                },
                Reason::PresenceHeld,
            ),
            (
                Work {
                    services: 1,
                    ..Work::default()
                },
                Reason::ServiceActive,
            ),
        ] {
            let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
            let pending = fixture.schedule();
            fixture.set_work(work);
            assert!(matches!(
                fixture.worker.countdown_once(pending),
                Countdown::Cancel(reason) if reason == expected
            ));
            assert!(fixture.power.cancel_if(pending));
            assert_eq!(fixture.pending_sleep(), None);
        }
    }

    #[test]
    fn an_inhibitor_appearing_during_the_countdown_cancels_it() {
        for (foreign, expected) in [
            (Foreign::Readable(true), Reason::ForeignInhibitor),
            (Foreign::Unreadable, Reason::InhibitorsUnreadable),
            (Foreign::Unavailable, Reason::InhibitorsUnavailable),
        ] {
            let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
            let pending = fixture.schedule();
            fixture.set_foreign(foreign);
            assert!(matches!(
                fixture.worker.countdown_once(pending),
                Countdown::Cancel(reason) if reason == expected
            ));
        }
    }

    #[test]
    fn an_idle_period_that_restarts_during_the_countdown_cancels_it() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();
        // A second seated user has only just gone idle.
        fixture.desk.set(idle_since(1_100_000));
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Cancel(Reason::DeskIdleNotLongEnough)
        ));
    }

    #[test]
    fn a_user_return_written_to_the_presence_file_withdraws_the_sleep_at_the_deadline() {
        use crate::presence::{
            write_presence_atomic, PresenceDocument, PresenceState, PRESENCE_SCHEMA,
        };

        let temp = barge::testing::TempDir::new("idle-handback-presence").unwrap();
        let dir = temp.path().join("presence");
        std::fs::create_dir(&dir).unwrap();
        let write = |state: PresenceState, since: u64, refreshed: u64| {
            write_presence_atomic(
                &dir.join("tom.json"),
                &PresenceDocument {
                    schema: PRESENCE_SCHEMA.to_string(),
                    state,
                    since_unix_ms: since,
                    refreshed_at_unix_ms: refreshed,
                    source: "idle_monitor".to_string(),
                    idle_suspend_after_s: None,
                },
            )
            .unwrap();
        };

        let clock = Arc::new(FakeClock::new(1_100_000));
        let performed = Arc::new(AtomicUsize::new(0));
        let power = PowerController::new(
            Arc::new(FakePower {
                foreign: Arc::new(Mutex::new(Foreign::Readable(false))),
                performed: Arc::clone(&performed),
            }),
            clock.clone(),
        );
        write(PresenceState::Idle, 100_000, 1_100_000);
        let worker = Worker {
            clock: clock.clone(),
            power: power.clone(),
            desk: Arc::new(SystemDesk {
                presence: Some(PresenceConfig {
                    dir: dir.clone(),
                    max_age_s: 600,
                }),
                power: power.clone(),
                policy: None,
                seen_idle_at_unix_ms: Mutex::new(None),
            }),
            explicit_threshold_s: Some(900),
            work: Arc::new(|_now| Work::default()),
            admission: Arc::new(Mutex::new(())),
            sleep_notices: Arc::new(|| {
                Some(SleepNotices {
                    generation: 0,
                    count: 0,
                })
            }),
            last: Arc::new(Mutex::new(None)),
        };
        let _pending = match worker.step() {
            Step::Scheduled(pending) => pending,
            _ => panic!("expected the hand-back to schedule a sleep"),
        };

        // The helper publishes the return at once, so the deadline check sees
        // an active desk even though no periodic sample ran after it.
        write(PresenceState::Active, 1_150_000, 1_150_000);
        clock.advance(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        assert_eq!(power.fire_due(), None);
        assert_eq!(performed.load(Ordering::SeqCst), 0);
        assert_eq!(power.pending(), None);
    }

    #[test]
    fn a_policy_change_published_during_the_countdown_withdraws_the_sleep_at_the_deadline() {
        use crate::presence::{
            write_presence_atomic, PresenceDocument, PresenceState, PRESENCE_SCHEMA,
        };

        let temp = barge::testing::TempDir::new("idle-handback-policy").unwrap();
        let dir = temp.path().join("presence");
        std::fs::create_dir(&dir).unwrap();
        let write = |policy: Option<u64>, refreshed: u64| {
            write_presence_atomic(
                &dir.join("tom.json"),
                &PresenceDocument {
                    schema: PRESENCE_SCHEMA.to_string(),
                    state: PresenceState::Idle,
                    since_unix_ms: 100_000,
                    refreshed_at_unix_ms: refreshed,
                    source: "idle_monitor".to_string(),
                    idle_suspend_after_s: policy,
                },
            )
            .unwrap();
        };

        let clock = Arc::new(FakeClock::new(1_100_000));
        let performed = Arc::new(AtomicUsize::new(0));
        let power = PowerController::new(
            Arc::new(FakePower {
                foreign: Arc::new(Mutex::new(Foreign::Readable(false))),
                performed: Arc::clone(&performed),
            }),
            clock.clone(),
        );
        write(Some(900), 1_100_000);
        let worker = Worker {
            clock: clock.clone(),
            power: power.clone(),
            desk: Arc::new(SystemDesk {
                presence: Some(PresenceConfig {
                    dir: dir.clone(),
                    max_age_s: 600,
                }),
                power: power.clone(),
                policy: None,
                seen_idle_at_unix_ms: Mutex::new(None),
            }),
            explicit_threshold_s: None,
            work: Arc::new(|_now| Work::default()),
            admission: Arc::new(Mutex::new(())),
            sleep_notices: Arc::new(|| {
                Some(SleepNotices {
                    generation: 0,
                    count: 0,
                })
            }),
            last: Arc::new(Mutex::new(None)),
        };
        let _pending = match worker.step() {
            Step::Scheduled(pending) => pending,
            _ => panic!("expected the hand-back to schedule a sleep"),
        };

        // The desktop's policy becomes "never" while the desk stays idle and
        // the helper publishes it at once; the deadline check must see it.
        write(Some(0), 1_150_000);
        clock.advance(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        assert_eq!(power.fire_due(), None);
        assert_eq!(performed.load(Ordering::SeqCst), 0);
        assert_eq!(power.pending(), None);
    }

    #[test]
    fn a_notice_subscription_replaced_between_samples_ends_the_hand_back() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();

        // The stream is lost, a short sleep happens during the outage, and
        // another status or power call replaces the subscription before the
        // next sample. The count looks unchanged; the generation does not.
        fixture.replace_notice_subscription();
        fixture.clock.sleep(30_000);
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Cancel(Reason::MachineSlept)
        ));
        assert!(fixture.power.cancel_if(pending));
        assert_eq!(fixture.performed(), 0);
    }

    #[test]
    fn a_replaced_notice_subscription_withdraws_the_sleep_at_the_deadline() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let _pending = fixture.schedule();

        // Loss and reconnection both happen after the last sample, with a
        // short sleep across the deadline; the last check must see the break.
        fixture.replace_notice_subscription();
        fixture.clock.sleep(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        assert_eq!(fixture.power.fire_due(), None);
        assert_eq!(fixture.performed(), 0, "logind was never asked to sleep");
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_short_sleep_during_the_countdown_ends_the_hand_back() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();

        // Another actor suspends for thirty seconds: less than the clock-gap
        // slack, so only logind's sleep notice marks it.
        fixture.clock.sleep(30_000);
        fixture.note_sleep();
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Cancel(Reason::MachineSlept)
        ));
        assert!(fixture.power.cancel_if(pending));
        assert_eq!(fixture.performed(), 0);
    }

    #[test]
    fn an_unavailable_sleep_notice_stream_declines_the_hand_back() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        fixture.lose_sleep_notices();
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::SleepUnwatched)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_lost_sleep_notice_stream_withdraws_a_countdown() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();
        fixture.lose_sleep_notices();
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Cancel(Reason::SleepUnwatched)
        ));
        assert!(fixture.power.cancel_if(pending));
        assert_eq!(fixture.performed(), 0);
    }

    #[test]
    fn a_short_sleep_across_the_deadline_with_unwatchable_sleeps_withdraws_the_sleep() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let _pending = fixture.schedule();

        // The notice stream ends, and another actor sleeps the machine for
        // less than the clock-gap slack across the deadline. Continuity cannot
        // be established, so the sleep must not be requested again.
        fixture.lose_sleep_notices();
        fixture.clock.sleep(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        assert_eq!(fixture.power.fire_due(), None);
        assert_eq!(fixture.performed(), 0, "logind was never asked to sleep");
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_short_sleep_spanning_the_deadline_withdraws_the_sleep() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let _pending = fixture.schedule();

        // The machine resumes exactly at the deadline with fresh-looking idle
        // presence: the notice count, not the clock gap, must stop the sleep.
        fixture.clock.sleep(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        fixture.note_sleep();
        assert_eq!(fixture.power.fire_due(), None);
        assert_eq!(fixture.performed(), 0, "logind was never asked to sleep");
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_user_returning_after_the_last_sample_withdraws_the_sleep_at_the_deadline() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let _pending = fixture.schedule();

        // No periodic sample runs: the deadline alone must revalidate the desk
        // before logind is asked.
        fixture.user_returns();
        fixture
            .clock
            .advance(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        assert_eq!(fixture.power.fire_due(), None);
        assert_eq!(fixture.performed(), 0, "logind was never asked to sleep");
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn an_inhibitor_arriving_after_the_last_sample_withdraws_the_sleep_at_the_deadline() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let _pending = fixture.schedule();
        fixture.set_foreign(Foreign::Readable(true));
        fixture
            .clock
            .advance(u64::from(HANDBACK_COUNTDOWN_S) * 1000);
        assert_eq!(fixture.power.fire_due(), None);
        assert_eq!(fixture.performed(), 0);
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_countdown_someone_else_owns_ends_the_watch_without_touching_it() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        let pending = fixture.schedule();
        assert!(fixture.power.cancel(), "drop our countdown");
        fixture
            .power
            .request(PowerActionKind::Restart, 30)
            .expect("accept another countdown");
        let other = fixture.power.pending().expect("the other countdown");
        assert!(matches!(
            fixture.worker.countdown_once(pending),
            Countdown::Ended
        ));
        assert_eq!(other.action, PowerActionKind::Restart);
        assert!(
            !fixture.power.cancel_if(pending),
            "our token never stops someone else's countdown"
        );
        assert_eq!(fixture.power.pending(), Some(other));
    }

    #[test]
    fn an_idle_desk_waits_for_the_threshold_then_suspends() {
        let fixture = fixture(1_000_000, idle_since(900_000), Some(900));
        assert_eq!(wait_at(fixture.worker.step()), Some(1_800_000));
        assert_eq!(fixture.pending_sleep(), None);

        fixture.clock.advance(799_000);
        assert_eq!(wait_at(fixture.worker.step()), Some(1_800_000));
        assert_eq!(fixture.pending_sleep(), None);

        fixture.clock.advance(1_000);
        assert!(matches!(fixture.worker.step(), Step::Scheduled(_)));
        assert!(fixture.pending_sleep().is_some());
    }

    #[test]
    fn a_returning_user_before_the_threshold_ends_the_wait() {
        let fixture = fixture(1_000_000, idle_since(950_000), Some(900));
        assert_eq!(wait_at(fixture.worker.step()), Some(1_850_000));

        fixture.user_returns();
        fixture.clock.advance(60_000);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::DeskActive)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn an_active_desk_declines() {
        let fixture = fixture(1_000_000, reading(DeskReading::Active, None), Some(900));
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::DeskActive)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn an_unknown_desk_never_counts_as_idle() {
        let fixture = fixture(10_000_000, reading(DeskReading::Unknown, None), Some(900));
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::DeskUnknown)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_foreign_block_inhibitor_declines() {
        let fixture = build(
            idle_since(100_000),
            Some(900),
            Foreign::Readable(true),
            None,
        )
        .at(1_100_000);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::ForeignInhibitor)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn unreadable_or_absent_inhibitors_decline() {
        for (foreign, reason) in [
            (Foreign::Unavailable, Reason::InhibitorsUnavailable),
            (Foreign::Unreadable, Reason::InhibitorsUnreadable),
        ] {
            let fixture = build(idle_since(100_000), Some(900), foreign, None).at(1_100_000);
            assert!(matches!(
                fixture.worker.step(),
                Step::Declined(declined) if declined == reason
            ));
            assert_eq!(fixture.pending_sleep(), None);
        }
    }

    #[test]
    fn active_work_declines() {
        for (work, reason) in [
            (
                Work {
                    runs: 1,
                    ..Work::default()
                },
                Reason::RunActive,
            ),
            (
                Work {
                    services: 1,
                    ..Work::default()
                },
                Reason::ServiceActive,
            ),
            (
                Work {
                    presence_holds: 1,
                    ..Work::default()
                },
                Reason::PresenceHeld,
            ),
        ] {
            let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
            fixture.set_work(work);
            assert!(matches!(
                fixture.worker.step(),
                Step::Declined(declined) if declined == reason
            ));
            assert_eq!(fixture.pending_sleep(), None);
        }
    }

    #[test]
    fn an_existing_power_countdown_declines() {
        let fixture = fixture(1_100_000, idle_since(100_000), Some(900));
        fixture
            .power
            .request(PowerActionKind::Restart, 30)
            .expect("accept the caller's countdown");
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::PowerPending)
        ));
        assert_eq!(
            fixture.power.pending().map(|pending| pending.action),
            Some(PowerActionKind::Restart)
        );
    }

    #[test]
    fn a_run_admitted_after_the_first_reading_is_not_slept_under() {
        let calls = Arc::new(AtomicUsize::new(0));
        let work_calls = Arc::clone(&calls);
        let fixture = build(
            idle_since(100_000),
            Some(900),
            Foreign::Readable(false),
            Some(Arc::new(move |_now| {
                // The first reading sees an empty machine; a run is admitted
                // before the hand-back reaches its request under the gate.
                if work_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Work::default()
                } else {
                    Work {
                        runs: 1,
                        ..Work::default()
                    }
                }
            })),
        )
        .at(1_100_000);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::RunActive)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn an_unset_threshold_follows_the_desktop_policy() {
        // A desktop that never idle-suspends keeps the machine awake.
        let disabled = fixture(
            10_000_000,
            reading(DeskReading::Idle { since_unix_ms: 0 }, Some(0)),
            None,
        );
        assert!(matches!(
            disabled.worker.step(),
            Step::Declined(Reason::Disabled)
        ));
        assert_eq!(disabled.pending_sleep(), None);

        // A desktop that suspends later than the default moves the wait.
        let later = fixture(
            1_000_000,
            reading(
                DeskReading::Idle {
                    since_unix_ms: 900_000,
                },
                Some(1800),
            ),
            None,
        );
        assert_eq!(wait_at(later.worker.step()), Some(2_700_000));

        // No policy at all falls back to the default.
        let fallback = fixture(
            1_000_000,
            reading(
                DeskReading::Idle {
                    since_unix_ms: 900_000,
                },
                None,
            ),
            None,
        );
        assert_eq!(wait_at(fallback.worker.step()), Some(1_800_000));

        // The operator's explicit value outranks the desktop's.
        let explicit = fixture(
            1_000_000,
            reading(
                DeskReading::Idle {
                    since_unix_ms: 900_000,
                },
                Some(0),
            ),
            Some(900),
        );
        assert_eq!(wait_at(explicit.worker.step()), Some(1_800_000));
    }

    #[test]
    fn a_zero_explicit_threshold_disables_the_hand_back() {
        let fixture = fixture(1_100_000, idle_since(0), Some(0));
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::Disabled)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn a_sleep_during_the_wait_ends_the_hand_back_instead_of_suspending_again() {
        let fixture = fixture(1_000_000, idle_since(950_000), Some(900));
        assert_eq!(wait_at(fixture.worker.step()), Some(1_850_000));

        // The desktop's own idle suspend takes the machine: the wall clock has
        // jumped on resume while the monotonic clock has not.
        fixture.clock.sleep(3 * 60 * 60 * 1000);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::MachineSlept)
        ));
        assert_eq!(fixture.pending_sleep(), None);
    }

    #[test]
    fn each_release_forgets_the_previous_idle_observation() {
        let fixture = fixture(1_000_000, idle_since(950_000), Some(900));
        let _ = fixture.worker.step();
        fixture.worker.begin_watch();
        assert_eq!(fixture.desk.resets.load(Ordering::SeqCst), 1);

        // The workstation path anchors idle time itself, so the reset means a
        // release after unobserved activity waits the full threshold again.
        let desk = SystemDesk {
            presence: None,
            power: fixture.power.clone(),
            policy: None,
            seen_idle_at_unix_ms: Mutex::new(None),
        };
        assert_eq!(
            desk.read(2_000_000).desk,
            DeskReading::Idle {
                since_unix_ms: 2_000_000
            }
        );
        desk.reset();
        assert_eq!(
            desk.read(5_000_000).desk,
            DeskReading::Idle {
                since_unix_ms: 5_000_000
            }
        );
    }

    #[test]
    fn a_build_without_power_never_starts_the_hand_back() {
        struct Unsupported;

        impl PowerBackend for Unsupported {
            fn supported(&self) -> bool {
                false
            }

            fn perform(&self, _action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
                Err(Error::new("unsupported"))
            }

            fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
                Err(Error::new("unsupported"))
            }
        }

        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(1_100_000));
        let power = PowerController::new(Arc::new(Unsupported), Arc::clone(&clock));
        assert!(Handback::start(clock, power, settings(None)).is_none());
    }

    #[test]
    fn an_explicitly_disabled_hand_back_never_starts() {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(1_100_000));
        let power = PowerController::new(
            Arc::new(FakePower {
                foreign: Arc::new(Mutex::new(Foreign::Readable(false))),
                performed: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::clone(&clock),
        );
        assert!(Handback::start(clock, power, settings(Some(0))).is_none());
    }

    #[test]
    fn a_release_starts_a_hand_back_that_shutdown_stops() {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(1_100_000));
        let power = PowerController::new(
            Arc::new(FakePower {
                foreign: Arc::new(Mutex::new(Foreign::Readable(false))),
                performed: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::clone(&clock),
        );
        let handback = Handback::start(clock, power.clone(), settings(Some(900)))
            .expect("the hand-back starts");
        handback.release_notifier()();
        handback.stop();
        assert_eq!(power.pending(), None);
    }

    fn settings(explicit_threshold_s: Option<u64>) -> HandbackSettings {
        HandbackSettings {
            presence: None,
            explicit_threshold_s,
            policy: None,
            work: Arc::new(|_now| Work {
                runs: 1,
                ..Work::default()
            }),
            admission: Arc::new(Mutex::new(())),
        }
    }
}
