use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Debug)]
struct FakeClock {
    unix_ms: AtomicU64,
    monotonic_ms: AtomicU64,
}

impl FakeClock {
    fn new(unix_ms: u64, monotonic_ms: u64) -> Self {
        Self {
            unix_ms: AtomicU64::new(unix_ms),
            monotonic_ms: AtomicU64::new(monotonic_ms),
        }
    }

    fn advance(&self, delta_ms: u64) {
        self.unix_ms.fetch_add(delta_ms, Ordering::SeqCst);
        self.monotonic_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_unix_ms(&self) -> u64 {
        self.unix_ms.load(Ordering::SeqCst)
    }
}

impl PresenceClock for FakeClock {
    fn monotonic(&self) -> Option<Duration> {
        Some(Duration::from_millis(
            self.monotonic_ms.load(Ordering::SeqCst),
        ))
    }
}

struct FakeSource {
    idle_ms: Mutex<Option<u64>>,
    inhibited: AtomicBool,
    armed_count: AtomicUsize,
    fail_idle_watch: AtomicBool,
    confirm: AtomicBool,
    idle_thresholds: Mutex<Vec<u64>>,
}

impl FakeSource {
    fn new(idle_ms: Option<u64>) -> Self {
        Self {
            idle_ms: Mutex::new(idle_ms),
            inhibited: AtomicBool::new(false),
            armed_count: AtomicUsize::new(0),
            fail_idle_watch: AtomicBool::new(false),
            confirm: AtomicBool::new(true),
            idle_thresholds: Mutex::new(Vec::new()),
        }
    }

    fn set_idle_ms(&self, value: Option<u64>) {
        *self.idle_ms.lock().unwrap() = value;
    }
}

impl IdleSource for FakeSource {
    fn supports_activity_confirmation(&self) -> bool {
        self.confirm.load(Ordering::SeqCst)
    }

    fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
        if self.fail_idle_watch.load(Ordering::SeqCst) {
            Err(Error::new("idle watch unavailable"))
        } else {
            self.idle_thresholds.lock().unwrap().push(threshold_ms);
            Ok(())
        }
    }

    fn idle_time_ms(&self) -> Option<u64> {
        *self.idle_ms.lock().unwrap()
    }

    fn arm_user_active_watch(&self) -> Result<()> {
        self.armed_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl InhibitorSource for FakeSource {
    fn is_idle_inhibited(&self) -> bool {
        self.inhibited.load(Ordering::SeqCst)
    }
}

fn read_doc(path: &Path) -> PresenceDocument {
    let bytes = fs::read(path).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).unwrap().ino()
}

#[test]
fn threshold_events_work_without_a_counter_and_observe_the_first_idle_bound() {
    struct ThresholdWatch(Mutex<Vec<u64>>);

    impl IdleSource for ThresholdWatch {
        fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
            self.0.lock().unwrap().push(threshold_ms);
            Ok(())
        }

        fn idle_time_ms(&self) -> Option<u64> {
            None
        }

        fn threshold_events_only(&self) -> bool {
            true
        }

        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }
    }

    let temp = barge::testing::TempDir::new("barged-presence-events-only").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let idle = Arc::new(ThresholdWatch(Mutex::default()));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(idle.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    clock.advance(300_000);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    let doc = read_doc(&out);
    assert_eq!(doc.state, PresenceState::Idle);
    assert_eq!(doc.source, SOURCE_IDLE_MONITOR);

    let resumed_at = clock.now_unix_ms();
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    // The wake runs the activity confirmation instead of assuming the desk
    // is active: the desk reads idle while the window runs.
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    assert_eq!(*idle.0.lock().unwrap(), [300_000, 2_000]);

    // Input through the confirm span publishes active with `since` at the
    // resume, holding the shorter first threshold while the resume awaits
    // its first idle transition. On this source silence is what sustained
    // input looks like: the freshly armed notification only reports a
    // crossing, and no `idled` arrives while input keeps coming.
    clock.advance(3_000);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    let resumed = read_doc(&out);
    assert_eq!(resumed.state, PresenceState::Active);
    assert_eq!(resumed.since_unix_ms, resumed_at);
    assert_eq!(*idle.0.lock().unwrap(), [300_000, 2_000, 60_000]);

    clock.advance(60_000);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(3_000);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
    assert_eq!(
        *idle.0.lock().unwrap(),
        [300_000, 2_000, 60_000, 2_000, 300_000]
    );

    monitor
        .handle_event(PresenceEvent::IdleMonitorAvailable(false))
        .unwrap();
    assert!(!out.exists());
}

#[test]
fn helper_writes_atomically_only_on_transitions_plus_heartbeats() {
    let temp = barge::testing::TempDir::new("barged-presence-transitions").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 10_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();

    let first = read_doc(&out);
    assert_eq!(first.schema, PRESENCE_SCHEMA);
    assert_eq!(first.state, PresenceState::Active);
    assert_eq!(first.since_unix_ms, 1_000_000);
    assert_eq!(first.refreshed_at_unix_ms, 1_000_000);
    assert_eq!(first.source, SOURCE_IDLE_MONITOR);
    let first_inode = inode(&out);

    // No temporary files remain in the directory after atomic rename.
    let entries: Vec<_> = fs::read_dir(temp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["tom.json"]);

    // Repeated UserActive event without a state change does NOT rewrite.
    clock.advance(10_000);
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    monitor.tick_heartbeat().unwrap();
    assert_eq!(inode(&out), first_inode);
    assert_eq!(read_doc(&out).refreshed_at_unix_ms, 1_000_000);

    // Before the 5-minute heartbeat, tick_heartbeat is a no-op.
    clock.advance(289_999);
    monitor.tick_heartbeat().unwrap();
    assert_eq!(inode(&out), first_inode);

    // At 5 minutes, heartbeat atomically replaces the file with a fresh
    // refreshed_at while preserving since_unix_ms.
    clock.advance(1);
    monitor.tick_heartbeat().unwrap();
    let heartbeat_inode = inode(&out);
    assert_ne!(heartbeat_inode, first_inode);
    let after_hb = read_doc(&out);
    assert_eq!(after_hb.state, PresenceState::Active);
    assert_eq!(after_hb.since_unix_ms, 1_000_000);
    assert_eq!(after_hb.refreshed_at_unix_ms, 1_300_000);

    // Idle watch fires -> transitions to Idle and arms UserActiveWatch.
    clock.advance(5_000);
    source.set_idle_ms(Some(300_000));
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    let idle_inode = inode(&out);
    assert_ne!(idle_inode, heartbeat_inode);
    assert_eq!(source.armed_count.load(Ordering::SeqCst), 1);
    let idle_doc = read_doc(&out);
    assert_eq!(idle_doc.state, PresenceState::Idle);
    assert_eq!(idle_doc.since_unix_ms, 1_305_000);
    assert_eq!(idle_doc.refreshed_at_unix_ms, 1_305_000);
    assert_eq!(idle_doc.source, SOURCE_IDLE_MONITOR);

    // Duplicate idle event does not rewrite.
    clock.advance(1_000);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(inode(&out), idle_inode);

    // Locking flips to Locked; unlocking flips back to Active when input is fresh.
    clock.advance(2_000);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
        .unwrap();
    let locked_doc = read_doc(&out);
    assert_eq!(locked_doc.state, PresenceState::Locked);
    assert_eq!(locked_doc.source, SOURCE_LOGIND);

    clock.advance(2_000);
    source.set_idle_ms(Some(500));
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
        .unwrap();
    let unlocked_doc = read_doc(&out);
    assert_eq!(unlocked_doc.state, PresenceState::Active);
    assert_eq!(unlocked_doc.source, SOURCE_IDLE_MONITOR);

    // Losing console ownership (fast user switching -> Inactive) immediately
    // flips from Active to Idle, and Unknown removes the file.
    clock.advance(2_000);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Inactive))
        .unwrap();
    let off_console_doc = read_doc(&out);
    assert_eq!(off_console_doc.state, PresenceState::Idle);
    assert_eq!(off_console_doc.source, SOURCE_LOGIND);

    clock.advance(1_000);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Unknown))
        .unwrap();
    assert!(!out.exists());
}

#[test]
fn proven_resume_reset_reports_idle_at_once() {
    let temp = barge::testing::TempDir::new("barged-presence-proven").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // The resume notice itself proves no input has followed it: idle at once,
    // with no five-minute wait.
    clock.advance(10_000);
    source.set_idle_ms(Some(10_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    let resumed = read_doc(&out);
    assert_eq!(resumed.state, PresenceState::Idle);
    assert_eq!(resumed.source, SOURCE_RESUME_GRACE);
    let resumed_inode = inode(&out);

    // A reset within the 2 s proof window is still the resume itself: the
    // file stays idle and is not rewritten.
    clock.advance(1_500);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(inode(&out), resumed_inode);
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
}

#[test]
fn ambiguous_reset_reads_active_then_idle_after_60_seconds_without_input() {
    let temp = barge::testing::TempDir::new("barged-presence-ambiguous").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(10_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();

    // A reset five seconds after resume cannot be proven the wake: the
    // reading is active, bounded by the post-resume threshold.
    clock.advance(5_000);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
    assert_eq!(read_doc(&out).source, SOURCE_IDLE_MONITOR);
    assert_eq!(source.idle_thresholds.lock().unwrap().last(), Some(&60_000));

    // 55 seconds after that reset, still inside the 60-second bound: active.
    clock.advance(50_000);
    source.set_idle_ms(Some(50_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // 60 seconds after the reset, the idle watch fires: idle.
    clock.advance(10_000);
    source.set_idle_ms(Some(60_000));
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    let idle = read_doc(&out);
    assert_eq!(idle.state, PresenceState::Idle);
    assert_eq!(idle.source, SOURCE_IDLE_MONITOR);

    // After that first idle transition, input is confirmed before activity.
    clock.advance(600_000);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(3_000);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
    assert_eq!(
        source.idle_thresholds.lock().unwrap().last(),
        Some(&300_000)
    );
}

#[test]
fn input_during_the_window_stays_active() {
    let temp = barge::testing::TempDir::new("barged-presence-window-input").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(10_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();

    // Ambiguous reset at 5 s, then input at 20 s: both read active.
    clock.advance(5_000);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(15_000);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // 40 s after the last input: still inside its 60-second bound.
    clock.advance(40_000);
    source.set_idle_ms(Some(40_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // 60 s after the last input: idle.
    clock.advance(20_000);
    source.set_idle_ms(Some(60_000));
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
}

#[test]
fn sampled_read_after_wake_and_input_reports_active() {
    // A sampler that first reads after both the wake and one input sees only
    // the input's reset. That reset is ambiguous, so it reads active.
    let temp = barge::testing::TempDir::new("barged-presence-sampled").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(10_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    clock.advance(12_000);
    source.set_idle_ms(Some(2_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
}

#[test]
fn sleep_while_idle_then_resume_without_input_stays_idle() {
    let temp = barge::testing::TempDir::new("barged-presence-idle-resume").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    // Idle for 20 minutes before suspend.
    let source = Arc::new(FakeSource::new(Some(1_200_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    let idle_inode = inode(&out);

    // Resume with the counter untouched: idle, and it stays idle.
    clock.advance(10_000);
    source.set_idle_ms(Some(1_210_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    assert_eq!(inode(&out), idle_inode);
    clock.advance(100_000);
    source.set_idle_ms(Some(1_310_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(inode(&out), idle_inode);
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
}

#[test]
fn sleep_while_active_then_resume_without_input_becomes_idle_at_once() {
    let temp = barge::testing::TempDir::new("barged-presence-active-resume").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // Resume with nobody at the desk: idle right away, not after the
    // five-minute idle watch.
    clock.advance(20_000);
    source.set_idle_ms(Some(20_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    let resumed = read_doc(&out);
    assert_eq!(resumed.state, PresenceState::Idle);
    assert_eq!(resumed.source, SOURCE_RESUME_GRACE);
}

/// Wake reset at 5 s, then input at 40 s, then quiet. Input past the old
/// 30-second window must keep the first-idle bound: the threshold stays 60 s
/// and idle comes 60 s after the last input, never five minutes.
fn wake_then_input_after_thirty_seconds(by_watch_events: bool) {
    let temp = barge::testing::TempDir::new("barged-presence-after-window").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(10_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    source.idle_thresholds.lock().unwrap().clear();

    // Wake reset at 5 s: active, the first idle transition 60 s ahead.
    clock.advance(5_000);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // Input at 40 s, past the old window: still active, still bounded.
    clock.advance(35_000);
    source.set_idle_ms(Some(0));
    let input = if by_watch_events {
        PresenceEvent::UserActive
    } else {
        PresenceEvent::Refresh
    };
    monitor.handle_event(input).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // Quiet for 50 s after that input: still active.
    clock.advance(50_000);
    source.set_idle_ms(Some(50_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // 60 s after that input: the first idle transition.
    clock.advance(10_000);
    source.set_idle_ms(Some(60_000));
    let idle = if by_watch_events {
        PresenceEvent::IdleThresholdReached
    } else {
        PresenceEvent::Refresh
    };
    monitor.handle_event(idle).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    assert!(
        source
            .idle_thresholds
            .lock()
            .unwrap()
            .iter()
            .all(|threshold| *threshold == 60_000),
        "no five-minute threshold is armed before the first idle transition"
    );
}

/// An untouched counter read at 1 s proves the resume, so the machine reads
/// idle. Mutter's wake reset at `reset_at_s` then falls under the normal rule:
/// active with the five-minute threshold. That is the accepted cost of the
/// planner's ruling for a wake reset after a proven idle.
fn early_proven_read_then_delayed_wake_reset(reset_at_s: u64, by_watch_events: bool) {
    let temp = barge::testing::TempDir::new("barged-presence-early-proof").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(1_010_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    source.idle_thresholds.lock().unwrap().clear();

    // A sampled read at 1 s sees the counter untouched since before the notice.
    clock.advance(1_000);
    source.set_idle_ms(Some(1_011_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

    // The wake reset: active, under the five-minute rule.
    clock.advance((reset_at_s - 1) * 1_000);
    source.set_idle_ms(Some(0));
    let reset = if by_watch_events {
        PresenceEvent::UserActive
    } else {
        PresenceEvent::Refresh
    };
    monitor.handle_event(reset).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
    assert_eq!(
        source.idle_thresholds.lock().unwrap().last(),
        Some(&300_000)
    );

    // 60 s after that reset: still active, not idle.
    clock.advance(60_000);
    source.set_idle_ms(Some(60_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // Five minutes after that reset: idle.
    clock.advance(240_000);
    source.set_idle_ms(Some(300_000));
    let idle = if by_watch_events {
        PresenceEvent::IdleThresholdReached
    } else {
        PresenceEvent::Refresh
    };
    monitor.handle_event(idle).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    assert!(
        source
            .idle_thresholds
            .lock()
            .unwrap()
            .iter()
            .all(|threshold| *threshold == 300_000),
        "after a proven idle, only the five-minute threshold is armed"
    );
}

#[test]
fn delayed_wake_reset_after_proven_idle_is_five_minutes_on_sampled_reads() {
    early_proven_read_then_delayed_wake_reset(5, false);
}

#[test]
fn delayed_wake_reset_after_proven_idle_is_five_minutes_on_watch_events() {
    early_proven_read_then_delayed_wake_reset(5, true);
}

#[test]
fn a_reset_40_seconds_after_proven_idle_is_five_minutes_on_sampled_reads() {
    early_proven_read_then_delayed_wake_reset(40, false);
}

#[test]
fn a_reset_40_seconds_after_proven_idle_is_five_minutes_on_watch_events() {
    early_proven_read_then_delayed_wake_reset(40, true);
}

#[test]
fn real_input_long_after_proven_idle_uses_the_five_minute_threshold() {
    let temp = barge::testing::TempDir::new("barged-presence-long-input").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(1_010_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    clock.advance(1_000);
    source.set_idle_ms(Some(1_011_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    source.idle_thresholds.lock().unwrap().clear();

    // Real input 600 s after the notice: active, with the normal threshold.
    clock.advance(600_000);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
    assert_eq!(
        source.idle_thresholds.lock().unwrap().last(),
        Some(&300_000)
    );

    // 61 s of quiet after that input is not idle.
    clock.advance(61_000);
    source.set_idle_ms(Some(61_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
}

#[test]
fn input_after_30_seconds_keeps_the_first_idle_bound_on_sampled_reads() {
    wake_then_input_after_thirty_seconds(false);
}

#[test]
fn input_after_30_seconds_keeps_the_first_idle_bound_on_watch_events() {
    wake_then_input_after_thirty_seconds(true);
}

#[test]
fn an_early_wake_reset_does_not_hide_later_input() {
    let temp = barge::testing::TempDir::new("barged-presence-early-wake").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
    let source = Arc::new(FakeSource::new(Some(1_200_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    clock.advance(10_000);
    source.set_idle_ms(Some(1_210_000));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();

    // Wake reset half a second after resume: proven, still idle.
    clock.advance(500);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);

    // Input ten seconds after resume is ambiguous: active.
    clock.advance(9_500);
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
}

#[test]
fn active_idle_inhibitor_with_long_input_idle_gives_active_inhibitor() {
    let temp = barge::testing::TempDir::new("barged-presence-inhibitor").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(3_000_000, 100_000));
    // Input has been idle for 20 minutes (controller gaming).
    let source = Arc::new(FakeSource::new(Some(20 * 60 * 1000)));
    source.inhibited.store(true, Ordering::SeqCst);

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();

    let doc = read_doc(&out);
    assert_eq!(doc.state, PresenceState::Active);
    assert_eq!(doc.source, SOURCE_INHIBITOR);

    // When the inhibitor drops while input is still idle, state becomes Idle.
    clock.advance(1_000);
    source.inhibited.store(false, Ordering::SeqCst);
    monitor
        .handle_event(PresenceEvent::InhibitorChanged(false))
        .unwrap();
    let after = read_doc(&out);
    assert_eq!(after.state, PresenceState::Idle);
    assert_eq!(after.source, SOURCE_IDLE_MONITOR);
}

#[test]
fn refresh_recovers_from_a_missed_inhibitor_removal() {
    struct CachedInhibitor {
        provider: AtomicBool,
        cached: AtomicBool,
    }
    impl InhibitorSource for CachedInhibitor {
        fn is_idle_inhibited(&self) -> bool {
            self.cached.load(Ordering::SeqCst)
        }
        fn refresh_idle_inhibited(&self) -> bool {
            let current = self.provider.load(Ordering::SeqCst);
            self.cached.store(current, Ordering::SeqCst);
            current
        }
    }

    let temp = barge::testing::TempDir::new("presence-missed-inhibitor-removal").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(3_000_000, 100_000));
    let idle = Arc::new(FakeSource::new(Some(20 * 60 * 1000)));
    let inhibitors = Arc::new(CachedInhibitor {
        provider: AtomicBool::new(true),
        cached: AtomicBool::new(true),
    });
    let mut monitor = PresenceMonitor::new(&out, Some(idle), inhibitors.clone(), clock);
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert_eq!(read_doc(&out).source, SOURCE_INHIBITOR);

    // The provider changes without delivering an InhibitorChanged event.
    inhibitors.provider.store(false, Ordering::SeqCst);
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    let after = read_doc(&out);
    assert_eq!(after.state, PresenceState::Idle);
    assert_eq!(after.source, SOURCE_IDLE_MONITOR);
}

#[test]
fn unavailable_idle_monitor_falls_back_to_logind_and_clears_unknown() {
    let temp = barge::testing::TempDir::new("barged-presence-fallback").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(4_000_000, 200_000));
    let source = Arc::new(FakeSource::new(None));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    // Locked session is known from logind even without Mutter.
    monitor.init(SessionState::Locked).unwrap();
    let doc = read_doc(&out);
    assert_eq!(doc.state, PresenceState::Locked);
    assert_eq!(doc.source, SOURCE_LOGIND);

    // Unlocking without an idle monitor or inhibitor is unknown -> file removed.
    clock.advance(1_000);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
        .unwrap();
    assert!(!out.exists());

    // An idle inhibitor while Mutter is unavailable still reports Active (inhibitor).
    clock.advance(1_000);
    source.inhibited.store(true, Ordering::SeqCst);
    monitor
        .handle_event(PresenceEvent::InhibitorChanged(true))
        .unwrap();
    let inhibited = read_doc(&out);
    assert_eq!(inhibited.state, PresenceState::Active);
    assert_eq!(inhibited.source, SOURCE_INHIBITOR);
}

#[test]
fn failed_idle_watch_registration_falls_back_to_logind_even_when_idle_query_succeeds() {
    let temp = barge::testing::TempDir::new("barged-presence-watch-fail").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(4_500_000, 220_000));
    // GetIdletime succeeds (< 5m), but AddIdleWatch fails: helper must
    // fall back to logind (unknown when unlocked, locked when locked).
    let source = Arc::new(FakeSource::new(Some(1_000)));
    source.fail_idle_watch.store(true, Ordering::SeqCst);

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert!(!out.exists());

    clock.advance(1_000);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
        .unwrap();
    let locked = read_doc(&out);
    assert_eq!(locked.state, PresenceState::Locked);
    assert_eq!(locked.source, SOURCE_LOGIND);

    // If the watch starts working when the monitor comes back, active is published.
    clock.advance(1_000);
    source.fail_idle_watch.store(false, Ordering::SeqCst);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
        .unwrap();
    assert!(!out.exists());
    monitor
        .handle_event(PresenceEvent::IdleMonitorAvailable(true))
        .unwrap();
    let active = read_doc(&out);
    assert_eq!(active.state, PresenceState::Active);
    assert_eq!(active.source, SOURCE_IDLE_MONITOR);
}

#[test]
fn refresh_event_and_interval_detect_idle_and_inhibitor_without_extra_writes() {
    let temp = barge::testing::TempDir::new("barged-presence-refresh").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(5_000_000, 300_000));
    let source = Arc::new(FakeSource::new(Some(10_000)));

    source.confirm.store(false, Ordering::SeqCst);
    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    )
    .with_refresh_interval(Some(Duration::from_secs(15)));
    monitor.init(SessionState::ActiveGraphical).unwrap();
    let first_inode = inode(&out);

    // Next wait tracks remaining time to 5m threshold (~290s).
    let (wait, refresh) = monitor.next_wait();
    assert_eq!(wait, Duration::from_secs(290));
    assert!(refresh);

    // Refresh while still active does not rewrite.
    clock.advance(60_000);
    source.set_idle_ms(Some(70_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(inode(&out), first_inode);

    // Refresh once past 5m threshold flips to Idle.
    clock.advance(230_000);
    source.set_idle_ms(Some(300_000));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    let idle = read_doc(&out);
    assert_eq!(idle.state, PresenceState::Idle);
    assert_eq!(idle.source, SOURCE_IDLE_MONITOR);

    // While idle, next_wait is capped at the refresh interval (15s).
    let (wait, refresh) = monitor.next_wait();
    assert_eq!(wait, Duration::from_secs(15));
    assert!(refresh);

    // Returning user input flips Idle -> Active on the next Refresh.
    clock.advance(15_000);
    source.set_idle_ms(Some(500));
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    let active = read_doc(&out);
    let active_inode = inode(&out);
    assert_eq!(active.state, PresenceState::Active);
    assert_eq!(active.source, SOURCE_IDLE_MONITOR);

    // Acquiring a display assertion while already Active changes only the
    // source in memory (no file rewrite), while still engaging the 15s cap;
    // dropping it later while HID-idle flips back to Idle.
    clock.advance(100_000);
    source.set_idle_ms(Some(310_000));
    source.inhibited.store(true, Ordering::SeqCst);
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    assert_eq!(inode(&out), active_inode);
    let still_active = read_doc(&out);
    assert_eq!(still_active.state, PresenceState::Active);
    assert_eq!(still_active.source, SOURCE_IDLE_MONITOR);
    assert_eq!(monitor.next_wait(), (Duration::from_secs(15), true));

    clock.advance(15_000);
    source.inhibited.store(false, Ordering::SeqCst);
    monitor.handle_event(PresenceEvent::Refresh).unwrap();
    let dropped = read_doc(&out);
    assert_eq!(dropped.state, PresenceState::Idle);
    assert_eq!(dropped.source, SOURCE_IDLE_MONITOR);

    // When locked, next_wait waits for the full heartbeat (5m).
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
        .unwrap();
    let (wait, refresh) = monitor.next_wait();
    assert_eq!(wait, PRESENCE_HEARTBEAT_INTERVAL);
    assert!(!refresh);
}

#[test]
fn unchanged_state_does_not_rewrite_on_source_change_until_heartbeat() {
    let temp = barge::testing::TempDir::new("barged-presence-source-only").unwrap();
    let out = temp.child("tom.json");
    let clock = Arc::new(FakeClock::new(6_000_000, 400_000));
    let source = Arc::new(FakeSource::new(Some(1_000)));

    let mut monitor = PresenceMonitor::new(
        out.clone(),
        Some(source.clone()),
        source.clone(),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    let initial_inode = inode(&out);
    assert_eq!(read_doc(&out).source, SOURCE_IDLE_MONITOR);

    // Toggling inhibitors while Active changes source in memory only — no writes.
    for inhibited in [true, false, true] {
        clock.advance(5_000);
        source.inhibited.store(inhibited, Ordering::SeqCst);
        monitor
            .handle_event(PresenceEvent::InhibitorChanged(inhibited))
            .unwrap();
        assert_eq!(inode(&out), initial_inode);
        let on_disk = read_doc(&out);
        assert_eq!(on_disk.state, PresenceState::Active);
        assert_eq!(on_disk.source, SOURCE_IDLE_MONITOR);
        assert_eq!(on_disk.refreshed_at_unix_ms, 6_000_000);
    }

    // At the next heartbeat, the permitted write refreshes timestamp and
    // flushes the latest in-memory source while keeping since_unix_ms.
    clock.advance(285_000);
    monitor.tick_heartbeat().unwrap();
    let hb_inode = inode(&out);
    assert_ne!(hb_inode, initial_inode);
    let hb_doc = read_doc(&out);
    assert_eq!(hb_doc.state, PresenceState::Active);
    assert_eq!(hb_doc.since_unix_ms, 6_000_000);
    assert_eq!(hb_doc.refreshed_at_unix_ms, 6_300_000);
    assert_eq!(hb_doc.source, SOURCE_INHIBITOR);

    // Same while Idle: resume_grace -> idle_monitor -> logind never rewrites
    // while the state stays Idle, until a heartbeat runs.
    clock.advance(5_000);
    source.inhibited.store(false, Ordering::SeqCst);
    monitor
        .handle_event(PresenceEvent::InhibitorChanged(false))
        .unwrap();
    assert_eq!(inode(&out), hb_inode);
    source.set_idle_ms(Some(0));
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    let idle_inode = inode(&out);
    assert_ne!(idle_inode, hb_inode);
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

    clock.advance(300_000);
    source.set_idle_ms(Some(300_000));
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(inode(&out), idle_inode);
    assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

    clock.advance(5_000);
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Inactive))
        .unwrap();
    assert_eq!(inode(&out), idle_inode);
    assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

    monitor.tick_heartbeat().unwrap();
    assert_ne!(inode(&out), idle_inode);
    let idle_hb = read_doc(&out);
    assert_eq!(idle_hb.state, PresenceState::Idle);
    assert_eq!(idle_hb.since_unix_ms, 6_305_000);
    assert_eq!(idle_hb.source, SOURCE_LOGIND);
}

#[test]
fn read_presence_dir_handles_active_idle_stale_missing_and_multi_user() {
    let temp = barge::testing::TempDir::new("barged-presence-read").unwrap();
    let missing = temp.path().join("does-not-exist");
    assert_eq!(
        read_presence_dir(&missing, 1_000_000, 600),
        UserActivity::unknown()
    );
    assert_eq!(
        read_presence_dir(temp.path(), 1_000_000, 600),
        UserActivity::unknown()
    );

    let write_user = |name: &str, state: PresenceState, refreshed_at_unix_ms: u64| {
        write_presence_atomic(
            &temp.child(name),
            &PresenceDocument {
                schema: PRESENCE_SCHEMA.to_string(),
                state,
                since_unix_ms: 900_000,
                refreshed_at_unix_ms,
                source: SOURCE_IDLE_MONITOR.to_string(),
                idle_suspend_after_s: None,
            },
        )
        .unwrap();
    };

    // Fresh idle file -> inactive with presence_file source.
    write_user("tom.json", PresenceState::Idle, 950_000);
    assert_eq!(
        read_presence_dir(temp.path(), 1_000_000, 600),
        UserActivity {
            user_active: Some(false),
            source: UserActivitySource::PresenceFile,
        }
    );

    // Fresh active file -> active with presence_file source.
    write_user("tom.json", PresenceState::Active, 950_000);
    assert_eq!(
        read_presence_dir(temp.path(), 1_000_000, 600),
        UserActivity {
            user_active: Some(true),
            source: UserActivitySource::PresenceFile,
        }
    );

    // Stale file (> 600s old) -> unknown.
    assert_eq!(
        read_presence_dir(temp.path(), 950_000 + 600_001, 600),
        UserActivity::unknown()
    );

    // Multiple users: one idle, one active -> active wins.
    write_user("tom.json", PresenceState::Idle, 990_000);
    write_user("guest.json", PresenceState::Active, 995_000);
    assert_eq!(
        read_presence_dir(temp.path(), 1_000_000, 600),
        UserActivity {
            user_active: Some(true),
            source: UserActivitySource::PresenceFile,
        }
    );

    // Multiple users: stale active + fresh idle -> fresh idle wins.
    write_user("guest.json", PresenceState::Active, 100_000);
    assert_eq!(
        read_presence_dir(temp.path(), 1_000_000, 600),
        UserActivity {
            user_active: Some(false),
            source: UserActivitySource::PresenceFile,
        }
    );
}

#[test]
fn read_presence_activity_reports_the_deciding_file_source_verbatim() {
    let temp = barge::testing::TempDir::new("barged-presence-source").unwrap();
    let write_source = |name: &str,
                        state: PresenceState,
                        since_unix_ms: u64,
                        refreshed_at_unix_ms: u64,
                        source: &str| {
        write_presence_atomic(
            &temp.child(name),
            &PresenceDocument {
                schema: PRESENCE_SCHEMA.to_string(),
                state,
                since_unix_ms,
                refreshed_at_unix_ms,
                source: source.to_string(),
                idle_suspend_after_s: None,
            },
        )
        .unwrap();
    };

    // Missing directory -> unknown with no source.
    let missing = read_presence_activity(&temp.path().join("does-not-exist"), 1_000_000, 600);
    assert_eq!(missing.activity, UserActivity::unknown());
    assert_eq!(missing.source, None);

    // Single active file -> its verbatim source.
    write_source(
        "tom.json",
        PresenceState::Active,
        900_000,
        950_000,
        SOURCE_INHIBITOR,
    );
    let active = read_presence_activity(temp.path(), 1_000_000, 600);
    assert_eq!(
        active.activity,
        UserActivity {
            user_active: Some(true),
            source: UserActivitySource::PresenceFile,
        }
    );
    assert_eq!(active.source.as_deref(), Some(SOURCE_INHIBITOR));

    // Active wins over idle, and the active file's source is reported.
    write_source(
        "guest.json",
        PresenceState::Idle,
        990_000,
        990_000,
        SOURCE_IDLE_MONITOR,
    );
    let mixed = read_presence_activity(temp.path(), 1_000_000, 600);
    assert_eq!(mixed.activity.user_active, Some(true));
    assert_eq!(mixed.source.as_deref(), Some(SOURCE_INHIBITOR));

    // Among active files the latest transition wins.
    write_source(
        "deck.json",
        PresenceState::Active,
        995_000,
        995_000,
        SOURCE_RESUME_GRACE,
    );
    let latest = read_presence_activity(temp.path(), 1_000_000, 600);
    assert_eq!(latest.activity.user_active, Some(true));
    assert_eq!(latest.source.as_deref(), Some(SOURCE_RESUME_GRACE));
}

#[test]
fn read_presence_desk_reports_the_latest_idle_transition() {
    let temp = barge::testing::TempDir::new("barged-presence-desk").unwrap();
    let missing = temp.path().join("does-not-exist");
    assert_eq!(
        read_presence_desk(&missing, 1_000_000, 600).desk,
        DeskReading::Unknown
    );
    assert_eq!(
        read_presence_desk(temp.path(), 1_000_000, 600).desk,
        DeskReading::Unknown
    );

    let write_user_with_policy =
        |name: &str, state: PresenceState, since: u64, refreshed: u64, idle_suspend_after_s| {
            write_presence_atomic(
                &temp.child(name),
                &PresenceDocument {
                    schema: PRESENCE_SCHEMA.to_string(),
                    state,
                    since_unix_ms: since,
                    refreshed_at_unix_ms: refreshed,
                    source: SOURCE_IDLE_MONITOR.to_string(),
                    idle_suspend_after_s,
                },
            )
            .unwrap();
        };
    let write_user = |name: &str, state: PresenceState, since: u64, refreshed: u64| {
        write_user_with_policy(name, state, since, refreshed, None);
    };

    write_user("tom.json", PresenceState::Idle, 900_000, 950_000);
    assert_eq!(
        read_presence_desk(temp.path(), 1_000_000, 600).desk,
        DeskReading::Idle {
            since_unix_ms: 900_000
        }
    );

    // The latest transition wins, so one user who just went idle restarts the
    // wait instead of suspending under them.
    write_user("guest.json", PresenceState::Locked, 995_000, 995_000);
    assert_eq!(
        read_presence_desk(temp.path(), 1_000_000, 600).desk,
        DeskReading::Idle {
            since_unix_ms: 995_000
        }
    );

    // One active user means the desk is active.
    write_user("guest.json", PresenceState::Active, 996_000, 996_000);
    assert_eq!(
        read_presence_desk(temp.path(), 1_000_000, 600).desk,
        DeskReading::Active
    );

    // A stale active file does not hide a fresh idle one.
    write_user("guest.json", PresenceState::Active, 100_000, 100_000);
    assert_eq!(
        read_presence_desk(temp.path(), 1_000_000, 600).desk,
        DeskReading::Idle {
            since_unix_ms: 900_000
        }
    );

    // Stale-only is unknown, never idle.
    assert_eq!(
        read_presence_desk(temp.path(), 950_000 + 600_001, 600).desk,
        DeskReading::Unknown
    );

    // A corrupt file makes the whole reading unknown.
    std::fs::write(temp.child("broken.json"), b"not json").unwrap();
    assert_eq!(
        read_presence_desk(temp.path(), 1_000_000, 600).desk,
        DeskReading::Unknown
    );
}

#[test]
fn unlocked_inhibitor_stays_active_while_lock_overrides_inhibitor_and_unlock_restores_it() {
    let temp = barge::testing::TempDir::new("presence-lock-vs-inhibitor").unwrap();
    let output = temp.path().join("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000));
    let source = Arc::new(FakeSource::new(Some(
        USER_ACTIVE_IDLE_THRESHOLD_MS + 10_000,
    )));
    source.inhibited.store(true, Ordering::SeqCst);
    let mut monitor = PresenceMonitor::new(&output, Some(source.clone()), source.clone(), clock);

    // An unlocked active graphical session (even when past the idle threshold,
    // e.g. with an unlocked screensaver active) stays active under an inhibitor.
    monitor.init(SessionState::ActiveGraphical).unwrap();
    let doc = read_doc(&output);
    assert_eq!(doc.state, PresenceState::Active);
    assert_eq!(doc.source, SOURCE_INHIBITOR);

    // An actual session lock overrides the active inhibitor.
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
        .unwrap();
    let doc = read_doc(&output);
    assert_eq!(doc.state, PresenceState::Locked);
    assert_eq!(doc.source, SOURCE_LOGIND);

    // Unlocking while the inhibitor is still held restores active/inhibitor.
    monitor
        .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
        .unwrap();
    let doc = read_doc(&output);
    assert_eq!(doc.state, PresenceState::Active);
    assert_eq!(doc.source, SOURCE_INHIBITOR);

    // Dropping the inhibitor while idle transitions to idle/idle_monitor.
    source.inhibited.store(false, Ordering::SeqCst);
    monitor
        .handle_event(PresenceEvent::InhibitorChanged(false))
        .unwrap();
    let doc = read_doc(&output);
    assert_eq!(doc.state, PresenceState::Idle);
    assert_eq!(doc.source, SOURCE_IDLE_MONITOR);
}

#[test]
fn a_policy_change_is_published_while_the_desk_stays_idle() {
    let temp = barge::testing::TempDir::new("barged-presence-policy-change").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let cache = DesktopPolicyCache::default();
    cache.set(900);
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(Arc::new(FakeSource::new(Some(400_000)))),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    )
    .with_desktop_policy(cache.clone());
    monitor.init(SessionState::ActiveGraphical).unwrap();
    let before = read_doc(&out);
    assert_eq!(before.state, PresenceState::Idle);
    assert_eq!(before.idle_suspend_after_s, Some(900));

    // The reader observed "nothing" while the desk stayed idle: the loop is
    // woken and republishes at once, keeping the idle transition.
    cache.set(0);
    clock.advance(60_000);
    monitor.handle_event(PresenceEvent::PolicyChanged).unwrap();
    let after = read_doc(&out);
    assert_eq!(after.state, PresenceState::Idle);
    assert_eq!(after.since_unix_ms, before.since_unix_ms);
    assert_eq!(after.idle_suspend_after_s, Some(0));
    assert_eq!(after.refreshed_at_unix_ms, 1_060_000);
}

#[test]
fn the_published_document_carries_the_cached_desktop_idle_policy() {
    let temp = barge::testing::TempDir::new("barged-presence-policy").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let cache = DesktopPolicyCache::default();
    let source = Arc::new(FakeSource::new(Some(400_000)));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(source.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    )
    .with_desktop_policy(cache.clone());
    monitor.init(SessionState::ActiveGraphical).unwrap();
    // Nothing has been read yet: the document is written at once without it
    // rather than waiting for a settings read.
    assert_eq!(read_doc(&out).idle_suspend_after_s, None);

    // A returning user is published after confirmation with whatever the cache holds;
    // the monitor never calls the (potentially slow) settings source itself.
    cache.set(900);
    clock.advance(1_000);
    source.set_idle_ms(Some(1_000));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(3_000);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    let active = read_doc(&out);
    assert_eq!(active.state, PresenceState::Active);
    assert_eq!(active.idle_suspend_after_s, Some(900));

    // A policy change rides the next heartbeat without a state change.
    cache.set(0);
    clock.advance(PRESENCE_HEARTBEAT_INTERVAL.as_millis() as u64);
    monitor.tick_heartbeat().unwrap();
    assert_eq!(read_doc(&out).idle_suspend_after_s, Some(0));
}

#[test]
fn threshold_confirmation_rejects_strays_and_accepts_sustained_input() {
    struct Events(Mutex<Vec<u64>>);
    impl IdleSource for Events {
        fn arm_idle_watch(&self, ms: u64) -> Result<()> {
            self.0.lock().unwrap().push(ms);
            Ok(())
        }
        fn idle_time_ms(&self) -> Option<u64> {
            None
        }
        fn threshold_events_only(&self) -> bool {
            true
        }
        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }
    }
    let temp = barge::testing::TempDir::new("presence-confirm-events").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(Events(Mutex::new(Vec::new())));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(source.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    let idle = read_doc(&out);
    // One event, then a two-second gap: the original idle document remains.
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    assert_eq!(monitor.next_wait().0, Duration::from_secs(3));
    clock.advance(2_000);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(read_doc(&out), idle);
    assert_eq!(*source.0.lock().unwrap(), [300_000, 2_000]);
    // A burst lasting less than three seconds also ends in a gap.
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(2_900);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(read_doc(&out), idle);
    // Real input after the stray begins a fresh confirmation.
    clock.advance(500);
    let since = clock.now_unix_ms();
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(2_999);
    monitor.finish_confirmation();
    assert_eq!(read_doc(&out), idle);
    clock.advance(1);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    let active = read_doc(&out);
    assert_eq!(active.state, PresenceState::Active);
    assert_eq!(active.since_unix_ms, since);
    assert_eq!(*source.0.lock().unwrap().last().unwrap(), 300_000);
}

#[test]
fn counter_confirmation_rejects_a_gap_and_accepts_a_later_return() {
    let temp = barge::testing::TempDir::new("presence-confirm-counter").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(FakeSource::new(Some(300_000)));
    let mut monitor =
        PresenceMonitor::new(&out, Some(source.clone()), source.clone(), clock.clone());
    monitor.init(SessionState::ActiveGraphical).unwrap();
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(3_000);
    source.set_idle_ms(Some(3_000));
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);
    assert_eq!(
        *source.idle_thresholds.lock().unwrap().last().unwrap(),
        300_000
    );
    source.set_idle_ms(Some(0));
    let since = clock.now_unix_ms();
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(3_000);
    source.set_idle_ms(Some(500));
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
    assert_eq!(read_doc(&out).since_unix_ms, since);
}

#[test]
fn failed_confirmation_rearm_does_not_reuse_the_old_resume_time() {
    let temp = barge::testing::TempDir::new("presence-confirm-rearm-failure").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(FakeSource::new(Some(300_000)));
    let mut monitor =
        PresenceMonitor::new(&out, Some(source.clone()), source.clone(), clock.clone());
    monitor.init(SessionState::ActiveGraphical).unwrap();
    source.set_idle_ms(Some(0));
    monitor.handle_event(PresenceEvent::UserActive).unwrap();
    clock.advance(3_000);
    source.set_idle_ms(Some(500));
    source.fail_idle_watch.store(true, Ordering::SeqCst);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    assert!(!out.exists());

    // The restored source reads new activity immediately, without a second
    // confirmation to overwrite the timestamp from the failed attempt.
    clock.advance(10_000);
    let new_resume = clock.now_unix_ms();
    source.fail_idle_watch.store(false, Ordering::SeqCst);
    source.set_idle_ms(Some(0));
    monitor
        .handle_event(PresenceEvent::IdleMonitorAvailable(true))
        .unwrap();
    let active = read_doc(&out);
    assert_eq!(active.state, PresenceState::Active);
    assert_eq!(active.since_unix_ms, new_resume);
}

#[test]
fn wake_with_no_input_reads_idle_once_the_confirm_window_passes() {
    struct Events(Mutex<Vec<u64>>);
    impl IdleSource for Events {
        fn arm_idle_watch(&self, ms: u64) -> Result<()> {
            self.0.lock().unwrap().push(ms);
            Ok(())
        }
        fn idle_time_ms(&self) -> Option<u64> {
            None
        }
        fn threshold_events_only(&self) -> bool {
            true
        }
        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }
    }
    let temp = barge::testing::TempDir::new("presence-wake-no-input").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(Events(Mutex::new(Vec::new())));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(source.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);

    // The wake does not assume the desk is active: it arms the short
    // confirmation watch and reads idle while the window runs.
    clock.advance(10_000);
    let resumed_at = clock.now_unix_ms();
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    let during = read_doc(&out);
    assert_eq!(during.state, PresenceState::Idle);
    assert_eq!(during.since_unix_ms, resumed_at);
    assert_eq!(*source.0.lock().unwrap().last().unwrap(), CONFIRM_IDLE_MS);
    assert_eq!(monitor.next_wait().0, CONFIRM_SPAN);

    // No input: the compositor reports the already-idle seat through the
    // freshly armed short notification, and the wake reads idle.
    clock.advance(CONFIRM_IDLE_MS);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);

    // Still idle once the window passes.
    clock.advance(CONFIRM_SPAN.as_millis() as u64 - CONFIRM_IDLE_MS);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    let idle = read_doc(&out);
    assert_eq!(idle.state, PresenceState::Idle);
    assert_eq!(idle.since_unix_ms, resumed_at);
}

#[test]
fn wake_with_sustained_input_reads_active_with_since_at_the_resume() {
    struct Events(Mutex<Vec<u64>>);
    impl IdleSource for Events {
        fn arm_idle_watch(&self, ms: u64) -> Result<()> {
            self.0.lock().unwrap().push(ms);
            Ok(())
        }
        fn idle_time_ms(&self) -> Option<u64> {
            None
        }
        fn threshold_events_only(&self) -> bool {
            true
        }
        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }
    }
    let temp = barge::testing::TempDir::new("presence-wake-sustained").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(Events(Mutex::new(Vec::new())));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(source.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();

    clock.advance(10_000);
    let resumed_at = clock.now_unix_ms();
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Idle);

    // Input through the span, with no two-second gap: active, and `since`
    // is the resume, not the moment the span elapsed. Silence is what
    // sustained input looks like on this source: the freshly armed
    // notification never idles, so no `idled` (and therefore no `resumed`)
    // arrives while input keeps coming.
    clock.advance(CONFIRM_SPAN.as_millis() as u64);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    let active = read_doc(&out);
    assert_eq!(active.state, PresenceState::Active);
    assert_eq!(active.since_unix_ms, resumed_at);
    // The confirmed wake settles onto the shorter first idle threshold while
    // the resume awaits its first idle transition.
    assert_eq!(*source.0.lock().unwrap().last().unwrap(), 60_000);
}

#[test]
fn wake_with_one_stray_event_reads_idle() {
    struct Events(Mutex<Vec<u64>>);
    impl IdleSource for Events {
        fn arm_idle_watch(&self, ms: u64) -> Result<()> {
            self.0.lock().unwrap().push(ms);
            Ok(())
        }
        fn idle_time_ms(&self) -> Option<u64> {
            None
        }
        fn threshold_events_only(&self) -> bool {
            true
        }
        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }
    }
    let temp = barge::testing::TempDir::new("presence-wake-stray").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(Events(Mutex::new(Vec::new())));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(source.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();

    clock.advance(10_000);
    let resumed_at = clock.now_unix_ms();
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();

    // One stray hardware event after the wake, then a gap: the desk stays
    // idle, with `since` still at the resume. The stray itself is silent on
    // this source — a `resumed` can only follow an `idled` — and only
    // delays the idle crossing past the short notification's two seconds.
    clock.advance(2_500);
    monitor
        .handle_event(PresenceEvent::IdleThresholdReached)
        .unwrap();
    clock.advance(500);
    monitor.finish_confirmation();
    monitor.sync_file().unwrap();
    let idle = read_doc(&out);
    assert_eq!(idle.state, PresenceState::Idle);
    assert_eq!(idle.since_unix_ms, resumed_at);
}

#[test]
fn wake_without_confirmation_support_keeps_the_immediate_active_reading() {
    struct NoConfirm(Mutex<Vec<u64>>);
    impl IdleSource for NoConfirm {
        fn arm_idle_watch(&self, ms: u64) -> Result<()> {
            self.0.lock().unwrap().push(ms);
            Ok(())
        }
        fn idle_time_ms(&self) -> Option<u64> {
            None
        }
        fn threshold_events_only(&self) -> bool {
            true
        }
        fn supports_activity_confirmation(&self) -> bool {
            false
        }
        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }
    }
    let temp = barge::testing::TempDir::new("presence-wake-no-confirm").unwrap();
    let out = temp.child("user.json");
    let clock = Arc::new(FakeClock::new(1_000_000, 1_000_000));
    let source = Arc::new(NoConfirm(Mutex::new(Vec::new())));
    let mut monitor = PresenceMonitor::new(
        &out,
        Some(source.clone()),
        Arc::new(FakeSource::new(None)),
        clock.clone(),
    );
    monitor.init(SessionState::ActiveGraphical).unwrap();

    // A source that cannot run the confirmation keeps today's behaviour.
    clock.advance(10_000);
    monitor
        .handle_event(PresenceEvent::PrepareForSleep {
            starting: false,
            monotonic: clock.monotonic(),
        })
        .unwrap();
    assert_eq!(read_doc(&out).state, PresenceState::Active);
}
