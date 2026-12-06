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
//! status`, the app and `barge machine cancel` see it like any other request.
//! It fires only when the desk is idle for the configured time, no other
//! application holds a blocking sleep or idle inhibitor, and no work is
//! active. A returning user or a new run ends a pending hand-back.
//!
//! Linux only: on macOS barged takes no sleep assertion, so there is nothing to
//! hand back.

use std::fmt;
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge_machine::PowerActionKind;

use crate::config::PresenceConfig;
use crate::power::{Clock, PowerController};
use crate::presence::{self, DeskReading};
use crate::Result;

/// How long the hand-back's countdown runs before logind is asked to suspend.
/// The countdown is what makes the action visible to `barge machine status`,
/// the app and `barge machine cancel`, so it is not immediate.
pub(crate) const HANDBACK_COUNTDOWN_S: u32 = 60;

/// Longest the hand-back sleeps before re-reading the desk, inhibitors and
/// work. Short enough that a returning user cancels it promptly, long enough
/// that it does no busy work.
const RECHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How much further the wall clock than the monotonic clock may move between
/// two readings before the hand-back treats it as a sleep. A wait is never
/// longer than [`RECHECK_INTERVAL`], so this only catches a real suspend.
const SLEEP_GAP_SLACK: Duration = Duration::from_secs(120);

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

/// Everything one reading of the hand-back decides on. Plain data so the
/// decision is a function of it and tests never wait on a real clock.
pub(crate) struct Conditions {
    pub now_unix_ms: u64,
    /// `power.idle_suspend_after_s`; zero disables the hand-back.
    pub threshold_s: u64,
    pub desk: DeskReading,
    /// `None` when this build cannot list inhibitors, `Err` when logind could
    /// not be read. Both decline, because an unreadable inhibitor might be a
    /// game or a stream keeping the machine awake.
    pub foreign_inhibitor: Option<Result<bool>>,
    pub work: Work,
    pub power_pending: bool,
}

/// What the hand-back does with one reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The desk has been idle for the threshold and nothing else objects.
    Suspend,
    /// The desk is idle but not for the threshold yet. Look again at this
    /// moment, unless the user returns or work starts first.
    Wait {
        check_at_unix_ms: u64,
    },
    Decline(Reason),
}

/// Why the hand-back declined to suspend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Disabled,
    DeskActive,
    DeskUnknown,
    InhibitorsUnavailable,
    InhibitorsUnreadable,
    ForeignInhibitor,
    RunActive,
    ServiceActive,
    PresenceHeld,
    PowerPending,
    MachineSlept,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Disabled => "power.idle_suspend_after_s is 0",
            Self::DeskActive => "the desk is active",
            Self::DeskUnknown => "the desk state is unknown",
            Self::InhibitorsUnavailable => "this build cannot list inhibitors",
            Self::InhibitorsUnreadable => "logind's inhibitors could not be read",
            Self::ForeignInhibitor => "another application holds a sleep or idle inhibitor",
            Self::RunActive => "a run is active",
            Self::ServiceActive => "a service run is active",
            Self::PresenceHeld => "a client presence hold is active",
            Self::PowerPending => "a power action is already counting down",
            Self::MachineSlept => "the machine slept while the hand-back waited",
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
        match &self.foreign_inhibitor {
            None => return Decision::Decline(Reason::InhibitorsUnavailable),
            Some(Err(_)) => return Decision::Decline(Reason::InhibitorsUnreadable),
            Some(Ok(true)) => return Decision::Decline(Reason::ForeignInhibitor),
            Some(Ok(false)) => {}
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
pub(crate) trait DeskSource: Send + Sync {
    /// The valid desk reading at `now_unix_ms`.
    fn desk(&self, now_unix_ms: u64) -> DeskReading;
}

/// Reads the desk from the configured presence files, or from logind when no
/// presence directory is configured (a workstation unit).
struct SystemDesk {
    presence: Option<PresenceConfig>,
    power: PowerController,
    /// When this daemon first saw the desk idle, for a source that reports the
    /// idle state without its transition time. A logind reading is already a
    /// threshold crossing, so the wait still starts at its first sighting.
    seen_idle_at_unix_ms: Mutex<Option<u64>>,
}

impl DeskSource for SystemDesk {
    fn desk(&self, now_unix_ms: u64) -> DeskReading {
        if let Some(presence) = &self.presence {
            return presence::read_presence_desk(&presence.dir, now_unix_ms, presence.max_age_s);
        }
        match self.power.user_activity().user_active {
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
        }
    }
}

/// What one step of the hand-back did.
enum Step {
    /// A sleep countdown is running, and the hand-back is done for this
    /// release.
    Fired,
    /// The desk is idle but not for the threshold yet.
    Wait { check_at_unix_ms: u64 },
    /// Nothing to do for this release, for this reason.
    Declined(Reason),
    /// The backend refused the sleep request; another countdown may own it.
    Refused,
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
        presence: Option<PresenceConfig>,
        threshold_s: u64,
        work: Arc<dyn Fn(u64) -> Work + Send + Sync>,
    ) -> Option<Self> {
        if threshold_s == 0 || !power.supported() {
            return None;
        }
        let (events, receiver) = mpsc::channel();
        let worker = Worker {
            clock,
            power: power.clone(),
            desk: Arc::new(SystemDesk {
                presence,
                power,
                seen_idle_at_unix_ms: Mutex::new(None),
            }),
            work,
            threshold_s,
            last: Mutex::new(None),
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

    /// Stop the thread. It never suspends after this returns.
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
    work: Arc<dyn Fn(u64) -> Work + Send + Sync>,
    threshold_s: u64,
    /// The last reading's two clocks, so a sleep between readings is visible.
    last: Mutex<Option<Sample>>,
}

/// One reading of both clocks. The wall clock jumps across a sleep and the
/// monotonic clock does not, which is how a wait that spanned one is told
/// apart from a wait that did not.
struct Sample {
    wall_unix_ms: u64,
    monotonic: Instant,
}

impl Worker {
    fn run(&self, events: mpsc::Receiver<Event>) {
        loop {
            match events.recv() {
                Ok(Event::Released) => *lock(&self.last) = None,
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
                            Ok(Event::Released) => *lock(&self.last) = None,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    Step::Declined(reason) => {
                        if reason != Reason::Disabled {
                            eprintln!("barged: idle suspend hand-back declined: {reason}");
                        }
                        break;
                    }
                    Step::Fired | Step::Refused => break,
                }
            }
        }
    }

    /// Read everything the hand-back decides on, and suspend the machine when
    /// the reading allows it.
    fn step(&self) -> Step {
        let now_unix_ms = self.clock.now_unix_ms();
        let monotonic = self.clock.now_monotonic();
        if self.slept_since_last(now_unix_ms, monotonic) {
            return Step::Declined(Reason::MachineSlept);
        }
        let conditions = Conditions {
            now_unix_ms,
            threshold_s: self.threshold_s,
            desk: self.desk.desk(now_unix_ms),
            foreign_inhibitor: self.power.foreign_sleep_block(),
            work: (self.work)(now_unix_ms),
            power_pending: self.power.pending().is_some(),
        };
        match conditions.decide() {
            Decision::Suspend => self.suspend(&conditions),
            Decision::Wait { check_at_unix_ms } => Step::Wait { check_at_unix_ms },
            Decision::Decline(reason) => Step::Declined(reason),
        }
    }

    /// Whether the machine slept between this reading and the previous one.
    /// Acting on a wait that spanned a sleep would suspend the machine straight
    /// back after a resume, so it ends the hand-back instead.
    fn slept_since_last(&self, now_unix_ms: u64, monotonic: Instant) -> bool {
        let mut last = lock(&self.last);
        let slept = last.as_ref().is_some_and(|last| {
            let wall = u128::from(now_unix_ms.saturating_sub(last.wall_unix_ms));
            let steady = monotonic
                .saturating_duration_since(last.monotonic)
                .as_millis();
            steady + SLEEP_GAP_SLACK.as_millis() < wall
        });
        *last = Some(Sample {
            wall_unix_ms: now_unix_ms,
            monotonic,
        });
        slept
    }

    fn suspend(&self, conditions: &Conditions) -> Step {
        let since_unix_ms = match conditions.desk {
            DeskReading::Idle { since_unix_ms } => since_unix_ms,
            DeskReading::Active | DeskReading::Unknown => conditions.now_unix_ms,
        };
        let idle_s = conditions.now_unix_ms.saturating_sub(since_unix_ms) / 1000;
        match self
            .power
            .request(PowerActionKind::Sleep, HANDBACK_COUNTDOWN_S)
        {
            Ok(_) => {
                eprintln!(
                    "barged: the keep-awake lock is released and the desk has been idle for {idle_s}s; sleeping in {HANDBACK_COUNTDOWN_S}s (cancel with POST /v1/power/cancel)"
                );
                Step::Fired
            }
            Err(error) => {
                // Losing a race to another countdown needs no retry: that
                // countdown acts on the machine anyway.
                eprintln!("barged: idle suspend hand-back could not request a sleep: {error}");
                Step::Refused
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::power::{IdleInhibitor, PowerBackend, PowerTransition, Settled};
    use crate::Error;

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
        foreign: Foreign,
    }

    impl PowerBackend for FakePower {
        fn perform(&self, _action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
            Ok(Box::new(Settled))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
            Err(Error::new("the fake hand-back takes no lock"))
        }

        fn foreign_sleep_block(&self) -> Option<Result<bool>> {
            match self.foreign {
                Foreign::Unavailable => None,
                Foreign::Readable(blocked) => Some(Ok(blocked)),
                Foreign::Unreadable => Some(Err(Error::new("logind unavailable"))),
            }
        }
    }

    #[derive(Debug)]
    struct FakeDesk(Mutex<DeskReading>);

    impl DeskSource for FakeDesk {
        fn desk(&self, _now_unix_ms: u64) -> DeskReading {
            *lock(&self.0)
        }
    }

    struct Fixture {
        worker: Worker,
        desk: Arc<FakeDesk>,
        clock: Arc<FakeClock>,
        power: PowerController,
    }

    fn fixture(now_ms: u64, desk: DeskReading, threshold_s: u64) -> Fixture {
        fixture_with(
            now_ms,
            desk,
            threshold_s,
            Foreign::Readable(false),
            Work::default(),
        )
    }

    fn fixture_with(
        now_ms: u64,
        desk: DeskReading,
        threshold_s: u64,
        foreign: Foreign,
        work: Work,
    ) -> Fixture {
        let clock = Arc::new(FakeClock::new(now_ms));
        let power = PowerController::new(Arc::new(FakePower { foreign }), clock.clone());
        let desk = Arc::new(FakeDesk(Mutex::new(desk)));
        let desk_source: Arc<dyn DeskSource> = Arc::clone(&desk) as Arc<dyn DeskSource>;
        Fixture {
            worker: Worker {
                clock: clock.clone(),
                power: power.clone(),
                desk: desk_source,
                work: Arc::new(move |_now| work),
                threshold_s,
                last: Mutex::new(None),
            },
            desk,
            clock,
            power,
        }
    }

    fn pending_sleep(power: &PowerController) -> bool {
        power
            .pending()
            .is_some_and(|pending| pending.action == PowerActionKind::Sleep)
    }

    fn wait_at(step: Step) -> Option<u64> {
        match step {
            Step::Wait { check_at_unix_ms } => Some(check_at_unix_ms),
            Step::Fired | Step::Declined(_) | Step::Refused => None,
        }
    }

    #[test]
    fn an_idle_desk_past_the_threshold_suspends_through_a_cancellable_countdown() {
        let fixture = fixture(
            1_100_000,
            DeskReading::Idle {
                since_unix_ms: 100_000,
            },
            900,
        );
        assert!(matches!(fixture.worker.step(), Step::Fired));

        let pending = fixture
            .power
            .pending()
            .expect("a sleep countdown is pending");
        assert_eq!(pending.action, PowerActionKind::Sleep);
        assert_eq!(
            pending.deadline_unix_ms,
            1_100_000 + u64::from(HANDBACK_COUNTDOWN_S) * 1000
        );
        assert!(fixture.power.cancel(), "the operator can still cancel it");
    }

    #[test]
    fn an_idle_desk_waits_for_the_threshold_then_suspends() {
        let fixture = fixture(
            1_000_000,
            DeskReading::Idle {
                since_unix_ms: 900_000,
            },
            900,
        );
        assert_eq!(wait_at(fixture.worker.step()), Some(1_800_000));
        assert!(!pending_sleep(&fixture.power));

        fixture.clock.advance(799_000);
        assert_eq!(wait_at(fixture.worker.step()), Some(1_800_000));
        assert!(!pending_sleep(&fixture.power));

        fixture.clock.advance(1_000);
        assert!(matches!(fixture.worker.step(), Step::Fired));
        assert!(pending_sleep(&fixture.power));
    }

    #[test]
    fn a_returning_user_before_the_threshold_cancels_the_hand_back() {
        let fixture = fixture(
            1_000_000,
            DeskReading::Idle {
                since_unix_ms: 950_000,
            },
            900,
        );
        assert_eq!(wait_at(fixture.worker.step()), Some(1_850_000));

        *lock(&fixture.desk.0) = DeskReading::Active;
        fixture.clock.advance(60_000);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::DeskActive)
        ));
        assert!(!pending_sleep(&fixture.power));
    }

    #[test]
    fn an_active_desk_declines() {
        let fixture = fixture(1_000_000, DeskReading::Active, 900);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::DeskActive)
        ));
        assert!(!pending_sleep(&fixture.power));
    }

    #[test]
    fn an_unknown_desk_never_counts_as_idle() {
        let fixture = fixture(10_000_000, DeskReading::Unknown, 900);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::DeskUnknown)
        ));
        assert!(!pending_sleep(&fixture.power));
    }

    #[test]
    fn a_foreign_block_inhibitor_declines() {
        let fixture = fixture_with(
            1_100_000,
            DeskReading::Idle {
                since_unix_ms: 500_000,
            },
            900,
            Foreign::Readable(true),
            Work::default(),
        );
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::ForeignInhibitor)
        ));
        assert!(!pending_sleep(&fixture.power));
    }

    #[test]
    fn unreadable_or_absent_inhibitors_decline() {
        for (foreign, reason) in [
            (Foreign::Unavailable, Reason::InhibitorsUnavailable),
            (Foreign::Unreadable, Reason::InhibitorsUnreadable),
        ] {
            let fixture = fixture_with(
                1_100_000,
                DeskReading::Idle {
                    since_unix_ms: 500_000,
                },
                900,
                foreign,
                Work::default(),
            );
            assert!(matches!(
                fixture.worker.step(),
                Step::Declined(declined) if declined == reason
            ));
            assert!(!pending_sleep(&fixture.power));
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
            let fixture = fixture_with(
                1_100_000,
                DeskReading::Idle {
                    since_unix_ms: 500_000,
                },
                900,
                Foreign::Readable(false),
                work,
            );
            assert!(matches!(
                fixture.worker.step(),
                Step::Declined(declined) if declined == reason
            ));
            assert!(!pending_sleep(&fixture.power));
        }
    }

    #[test]
    fn an_existing_power_countdown_declines() {
        let fixture = fixture(
            1_100_000,
            DeskReading::Idle {
                since_unix_ms: 500_000,
            },
            900,
        );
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
    fn a_zero_threshold_disables_the_hand_back() {
        let fixture = fixture(1_100_000, DeskReading::Idle { since_unix_ms: 0 }, 0);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::Disabled)
        ));
        assert!(!pending_sleep(&fixture.power));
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
        assert!(
            Handback::start(clock, power, None, 900, Arc::new(|_now| Work::default())).is_none()
        );
    }

    #[test]
    fn a_source_without_a_transition_time_anchors_the_wait_at_its_first_idle_reading() {
        struct Inactive;

        impl PowerBackend for Inactive {
            fn perform(&self, _action: PowerActionKind) -> Result<Box<dyn PowerTransition>> {
                Ok(Box::new(Settled))
            }

            fn inhibit_idle_sleep(&self, _why: &str) -> Result<IdleInhibitor> {
                Err(Error::new("unused"))
            }

            fn user_active(&self) -> Option<bool> {
                Some(false)
            }
        }

        let clock = Arc::new(FakeClock::new(1_000_000));
        let desk = SystemDesk {
            presence: None,
            power: PowerController::new(Arc::new(Inactive), clock.clone()),
            seen_idle_at_unix_ms: Mutex::new(None),
        };
        assert_eq!(
            desk.desk(1_000_000),
            DeskReading::Idle {
                since_unix_ms: 1_000_000
            }
        );
        clock.advance(300_000);
        assert_eq!(
            desk.desk(1_300_000),
            DeskReading::Idle {
                since_unix_ms: 1_000_000
            }
        );
    }

    #[test]
    fn a_sleep_during_the_wait_ends_the_hand_back_instead_of_suspending_again() {
        let fixture = fixture(
            1_000_000,
            DeskReading::Idle {
                since_unix_ms: 950_000,
            },
            900,
        );
        assert_eq!(wait_at(fixture.worker.step()), Some(1_850_000));

        // The desktop's own idle suspend takes the machine: the wall clock has
        // jumped on resume while the monotonic clock has not.
        fixture.clock.sleep(3 * 60 * 60 * 1000);
        assert!(matches!(
            fixture.worker.step(),
            Step::Declined(Reason::MachineSlept)
        ));
        assert!(!pending_sleep(&fixture.power));
    }

    #[test]
    fn a_release_starts_a_hand_back_that_shutdown_stops() {
        // The thread waits for a release; a stop ends it without suspending.
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(1_100_000));
        let power = PowerController::new(
            Arc::new(FakePower {
                foreign: Foreign::Readable(false),
            }),
            Arc::clone(&clock),
        );
        let handback = Handback::start(
            clock,
            power.clone(),
            None,
            900,
            Arc::new(|_now| Work {
                runs: 1,
                ..Work::default()
            }),
        )
        .expect("the hand-back starts");
        handback.release_notifier()();
        handback.stop();
        assert_eq!(power.pending(), None);
    }
}
