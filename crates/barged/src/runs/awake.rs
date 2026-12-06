//! Idle-sleep inhibition for active runs and the linger after the last run.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use crate::{Clock, IdleInhibitor, PowerController};

/// Told whenever the last keep-awake lock is released, so the daemon can hand
/// idle suspend back to the desktop.
type ReleaseHook = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct RunAwake {
    inner: Arc<Inner>,
}

struct Inner {
    after_s: u64,
    clock: Arc<dyn Clock>,
    power: PowerController,
    state: Mutex<State>,
    changed: Condvar,
    release: Mutex<Option<ReleaseHook>>,
}

#[derive(Default)]
struct State {
    active_runs: usize,
    transitioning: bool,
    stopping: bool,
    linger: Option<Linger>,
}

struct Linger {
    deadline_unix_ms: u64,
    _inhibitor: IdleInhibitor,
}

pub(crate) struct ActiveRun {
    inner: Arc<Inner>,
    inhibitor: Option<IdleInhibitor>,
}

impl RunAwake {
    pub(crate) fn new(after_s: u64, clock: Arc<dyn Clock>, power: PowerController) -> Self {
        Self {
            inner: Arc::new(Inner {
                after_s: if power.supported() { after_s } else { 0 },
                clock,
                power,
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
                release: Mutex::new(None),
            }),
        }
    }

    /// Tell `hook` whenever the last keep-awake lock is released. The daemon
    /// uses it to hand idle suspend back to the desktop.
    pub(crate) fn on_release(&self, hook: ReleaseHook) {
        *lock(&self.inner.release) = Some(hook);
    }

    pub(crate) fn release_hook(&self) -> Option<ReleaseHook> {
        lock(&self.inner.release).clone()
    }

    pub(crate) fn begin_run(&self, request_id: &str) -> ActiveRun {
        let previous_linger = {
            let mut state = lock(&self.inner.state);
            while state.transitioning {
                state = self
                    .inner
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.active_runs = state.active_runs.saturating_add(1);
            let previous = state.linger.take();
            self.inner.changed.notify_all();
            previous
        };

        // Keep the old lock until the run's own lock attempt completes. This
        // avoids a gap where idle suspend could beat the new run's inhibitor.
        let inhibitor = match self
            .inner
            .power
            .inhibit_idle_sleep(&format!("remote run {request_id}"))
        {
            Ok(inhibitor) => {
                drop(previous_linger);
                Some(inhibitor)
            }
            Err(error) => {
                eprintln!("barged: run {request_id} continues without a sleep lock: {error}");
                previous_linger.map(|linger| linger._inhibitor)
            }
        };

        ActiveRun {
            inner: Arc::clone(&self.inner),
            inhibitor,
        }
    }

    pub(crate) fn keep_awake_until_unix_ms(&self) -> Option<u64> {
        self.expire_if_due();
        lock(&self.inner.state)
            .linger
            .as_ref()
            .map(|linger| linger.deadline_unix_ms)
    }

    pub(crate) fn release_linger(&self) {
        let linger = {
            let mut state = lock(&self.inner.state);
            while state.transitioning {
                state = self
                    .inner
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            let linger = state.linger.take();
            self.inner.changed.notify_all();
            linger
        };
        if linger.is_some() {
            // Release the lock itself before telling the daemon, so the
            // hand-back reads the machine as it will be after the release.
            drop(linger);
            notify_release(&self.inner);
        }
    }

    pub(crate) fn shutdown(&self) {
        let linger = {
            let mut state = lock(&self.inner.state);
            while state.transitioning {
                state = self
                    .inner
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            state.stopping = true;
            let linger = state.linger.take();
            self.inner.changed.notify_all();
            linger
        };
        drop(linger);
    }

    fn expire_if_due(&self) {
        expire_if_due(&self.inner);
    }
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        let inhibitor = self.inhibitor.take();
        let deadline = finish_run(&self.inner, inhibitor);
        if let Some(deadline) = deadline {
            start_expiry_thread(Arc::clone(&self.inner), deadline);
        }
    }
}

fn finish_run(inner: &Arc<Inner>, active_inhibitor: Option<IdleInhibitor>) -> Option<u64> {
    let (start_linger, last_finished, stopping) = {
        let mut state = lock(&inner.state);
        state.active_runs = state.active_runs.saturating_sub(1);
        let last_finished = state.active_runs == 0;
        let start_linger = last_finished && inner.after_s > 0 && !state.stopping;
        if start_linger {
            state.transitioning = true;
        }
        (start_linger, last_finished, state.stopping)
    };

    if !start_linger {
        drop(active_inhibitor);
        // With no linger the last run's end releases the machine at once, so
        // there is no timer to tell the daemon the lock has dropped.
        if last_finished && inner.after_s == 0 && !stopping {
            notify_release(inner);
        }
        return None;
    }

    let linger_inhibitor = match inner.power.inhibit_idle_sleep("keep awake after runs") {
        Ok(inhibitor) => Some(inhibitor),
        Err(error) => {
            eprintln!("barged: cannot keep the machine awake after runs: {error}");
            None
        }
    };

    let deadline = match linger_inhibitor {
        Some(inhibitor) => {
            let deadline_unix_ms = inner
                .clock
                .now_unix_ms()
                .saturating_add(inner.after_s.saturating_mul(1000));
            let mut state = lock(&inner.state);
            if state.stopping {
                state.transitioning = false;
                inner.changed.notify_all();
                drop(state);
                drop(inhibitor);
                None
            } else {
                state.linger = Some(Linger {
                    deadline_unix_ms,
                    _inhibitor: inhibitor,
                });
                state.transitioning = false;
                inner.changed.notify_all();
                Some(deadline_unix_ms)
            }
        }
        None => {
            let mut state = lock(&inner.state);
            state.transitioning = false;
            inner.changed.notify_all();
            None
        }
    };

    drop(active_inhibitor);
    deadline
}

fn start_expiry_thread(inner: Arc<Inner>, deadline_unix_ms: u64) {
    let timer_inner = Arc::clone(&inner);
    let spawned = thread::Builder::new()
        .name("barged-run-linger".to_string())
        .spawn(move || wait_for_expiry(timer_inner, deadline_unix_ms));
    if let Err(error) = spawned {
        eprintln!("barged: cannot start run-linger timer: {error}");
        // Do not leave a lock held forever if the timer cannot be created.
        release_if_deadline(&inner, deadline_unix_ms);
    }
}

fn wait_for_expiry(inner: Arc<Inner>, deadline_unix_ms: u64) {
    let mut state = lock(&inner.state);
    loop {
        if state
            .linger
            .as_ref()
            .is_none_or(|linger| linger.deadline_unix_ms != deadline_unix_ms)
        {
            return;
        }
        let remaining_ms = deadline_unix_ms.saturating_sub(inner.clock.now_unix_ms());
        if remaining_ms == 0 {
            state.linger.take();
            inner.changed.notify_all();
            drop(state);
            notify_release(&inner);
            return;
        }
        let (next, _) = inner
            .changed
            .wait_timeout(state, Duration::from_millis(remaining_ms))
            .unwrap_or_else(PoisonError::into_inner);
        state = next;
    }
}

fn expire_if_due(inner: &Arc<Inner>) {
    let linger = {
        let mut state = lock(&inner.state);
        let due = state
            .linger
            .as_ref()
            .is_some_and(|linger| inner.clock.now_unix_ms() >= linger.deadline_unix_ms);
        let linger = due.then(|| state.linger.take()).flatten();
        if due {
            inner.changed.notify_all();
        }
        linger
    };
    if linger.is_some() {
        drop(linger);
        notify_release(inner);
    }
}

fn release_if_deadline(inner: &Arc<Inner>, deadline_unix_ms: u64) {
    let linger = {
        let mut state = lock(&inner.state);
        let matches = state
            .linger
            .as_ref()
            .is_some_and(|linger| linger.deadline_unix_ms == deadline_unix_ms);
        let linger = matches.then(|| state.linger.take()).flatten();
        if matches {
            inner.changed.notify_all();
        }
        linger
    };
    if linger.is_some() {
        drop(linger);
        notify_release(inner);
    }
}

fn notify_release(inner: &Inner) {
    let hook = lock(&inner.release).clone();
    if let Some(hook) = hook {
        hook();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use crate::{Error, PowerBackend, PowerTransition};
    use barge_machine::PowerActionKind;

    #[derive(Debug)]
    struct FakeClock(AtomicU64);

    impl FakeClock {
        fn new(now_ms: u64) -> Self {
            Self(AtomicU64::new(now_ms))
        }

        fn advance(&self, delta_ms: u64) {
            self.0.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_unix_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    struct FakePower {
        held: Arc<AtomicUsize>,
        calls: AtomicUsize,
        fail_call: Arc<AtomicUsize>,
    }

    impl PowerBackend for FakePower {
        fn perform(&self, _action: PowerActionKind) -> crate::Result<Box<dyn PowerTransition>> {
            Err(Error::new("not used in linger tests"))
        }

        fn inhibit_idle_sleep(&self, _why: &str) -> crate::Result<IdleInhibitor> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == self.fail_call.load(Ordering::SeqCst) {
                return Err(Error::new("inhibitor refused"));
            }
            self.held.fetch_add(1, Ordering::SeqCst);
            Ok(IdleInhibitor::new(HeldLock(Arc::clone(&self.held))))
        }
    }

    #[derive(Debug)]
    struct HeldLock(Arc<AtomicUsize>);

    impl Drop for HeldLock {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn awake(
        after_s: u64,
        now_ms: u64,
    ) -> (RunAwake, Arc<FakeClock>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let clock = Arc::new(FakeClock::new(now_ms));
        let held = Arc::new(AtomicUsize::new(0));
        let fail_call = Arc::new(AtomicUsize::new(usize::MAX));
        let power = PowerController::new(
            Arc::new(FakePower {
                held: Arc::clone(&held),
                calls: AtomicUsize::new(0),
                fail_call: Arc::clone(&fail_call),
            }),
            clock.clone(),
        );
        (
            RunAwake::new(after_s, clock.clone(), power),
            clock,
            held,
            fail_call,
        )
    }

    #[test]
    fn linger_starts_after_the_last_of_overlapping_work() {
        let (awake, clock, held, _) = awake(600, 1_000);
        let batch = awake.begin_run("batch");
        let service = awake.begin_run("service");
        assert_eq!(held.load(Ordering::SeqCst), 2);
        drop(batch);
        clock.advance(600_000);
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
        drop(service);
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), Some(1_201_000));
    }

    #[test]
    fn last_run_lock_is_held_until_linger_expires() {
        let (awake, clock, held, _) = awake(600, 1_000);
        drop(awake.begin_run("one"));
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), Some(601_000));

        clock.advance(599_999);
        awake.expire_if_due();
        assert_eq!(held.load(Ordering::SeqCst), 1);
        clock.advance(1);
        awake.expire_if_due();
        assert_eq!(held.load(Ordering::SeqCst), 0);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
    }

    #[test]
    fn a_new_run_reuses_awake_time_and_restarts_linger_when_it_finishes() {
        let (awake, clock, held, _) = awake(600, 1_000);
        drop(awake.begin_run("one"));
        assert_eq!(held.load(Ordering::SeqCst), 1);

        clock.advance(100_000);
        let next = awake.begin_run("two");
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
        drop(next);

        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), Some(701_000));
    }

    #[test]
    fn zero_linger_releases_the_run_lock_at_completion() {
        let (awake, _clock, held, _) = awake(0, 1_000);
        let run = awake.begin_run("one");
        assert_eq!(held.load(Ordering::SeqCst), 1);
        drop(run);
        assert_eq!(held.load(Ordering::SeqCst), 0);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
    }

    #[test]
    fn explicit_power_action_releases_the_linger_lock() {
        let (awake, _clock, held, _) = awake(600, 1_000);
        drop(awake.begin_run("one"));
        assert_eq!(held.load(Ordering::SeqCst), 1);
        awake.release_linger();
        assert_eq!(held.load(Ordering::SeqCst), 0);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
    }

    #[test]
    fn linger_expiry_notifies_the_release_once() {
        let (awake, clock, _held, _) = awake(600, 1_000);
        let released = Arc::new(AtomicUsize::new(0));
        let hook = Arc::clone(&released);
        awake.on_release(Arc::new(move || {
            hook.fetch_add(1, Ordering::SeqCst);
        }));
        drop(awake.begin_run("one"));
        assert_eq!(awake.keep_awake_until_unix_ms(), Some(601_000));

        clock.advance(599_999);
        assert_eq!(awake.keep_awake_until_unix_ms(), Some(601_000));
        assert_eq!(released.load(Ordering::SeqCst), 0);

        clock.advance(1);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
        assert_eq!(released.load(Ordering::SeqCst), 1);

        // Nothing is left to release, so a later poll does not notify again.
        clock.advance(60_000);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn zero_linger_notifies_when_the_last_run_ends() {
        let (awake, _clock, _held, _) = awake(0, 1_000);
        let released = Arc::new(AtomicUsize::new(0));
        let hook = Arc::clone(&released);
        awake.on_release(Arc::new(move || {
            hook.fetch_add(1, Ordering::SeqCst);
        }));
        let first = awake.begin_run("one");
        let second = awake.begin_run("two");
        drop(first);
        assert_eq!(released.load(Ordering::SeqCst), 0);
        drop(second);
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_explicit_power_action_notifies_the_release_it_forces() {
        let (awake, _clock, held, _) = awake(600, 1_000);
        let released = Arc::new(AtomicUsize::new(0));
        let hook = Arc::clone(&released);
        awake.on_release(Arc::new(move || {
            hook.fetch_add(1, Ordering::SeqCst);
        }));
        drop(awake.begin_run("one"));

        awake.release_linger();
        assert_eq!(held.load(Ordering::SeqCst), 0);
        assert_eq!(released.load(Ordering::SeqCst), 1);

        // Nothing was held, so a second release is not a lock release.
        awake.release_linger();
        assert_eq!(released.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn shutdown_releases_without_notifying() {
        let (awake, _clock, held, _) = awake(600, 1_000);
        let released = Arc::new(AtomicUsize::new(0));
        let hook = Arc::clone(&released);
        awake.on_release(Arc::new(move || {
            hook.fetch_add(1, Ordering::SeqCst);
        }));
        drop(awake.begin_run("one"));
        awake.shutdown();
        assert_eq!(held.load(Ordering::SeqCst), 0);
        assert_eq!(released.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_refused_run_lock_keeps_the_existing_linger_lock() {
        let (awake, _clock, held, fail_call) = awake(600, 1_000);
        drop(awake.begin_run("one"));
        assert_eq!(held.load(Ordering::SeqCst), 1);

        // The first run lock and its linger used calls 0 and 1.
        fail_call.store(2, Ordering::SeqCst);
        let next = awake.begin_run("two");
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), None);

        drop(next);
        assert_eq!(held.load(Ordering::SeqCst), 1);
        assert_eq!(awake.keep_awake_until_unix_ms(), Some(601_000));
    }
}
