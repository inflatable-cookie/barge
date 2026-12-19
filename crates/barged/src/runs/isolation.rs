//! Native-run isolation as `RunManager` sees it: the mode resolved from
//! `runs.isolation` when the manager is built, the startup probe's result, and
//! the unit a native command runs in. The launcher itself is in `native_unit`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use barge::{Barge, Location};
use barge_machine::NativeIsolationState;

use crate::config::RunIsolation;
use crate::runs::exec::NativeUnit;
use crate::runs::{
    declare_area, landlock, native_unit, run_error_message, transient, RunManager, AREA_NAMESPACE,
    LOGS_AREA, MIRRORS_AREA,
};
use crate::Clock;

/// Minimum interval between background re-probes triggered by state reads
/// after a transient isolation probe refusal.
const REFUSED_REPROBE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProbeState {
    Unprobed,
    Ready,
    Refused {
        reason: String,
        probed_at: Instant,
        refreshing: bool,
    },
}

/// How native runs are isolated, resolved when the manager is built.
#[derive(Debug)]
pub(super) enum NativeIsolation {
    /// Native commands are barged's direct children.
    Direct,
    /// Native commands run in a transient unit. `state` records the last probe
    /// outcome; once ready it is not repeated, and a refusal is probed again on
    /// the next native start or via bounded background refreshes on state reads.
    Unit {
        runtime_dir: PathBuf,
        registry_dir: PathBuf,
        state: Arc<Mutex<ProbeState>>,
        probe_lock: Arc<Mutex<()>>,
    },
    /// Native runs are refused, for this reason.
    Refused(String),
}

fn refusal_with_opt_out(reason: String) -> String {
    format!("{reason}; set runs.isolation to \"none\" to opt out of native isolation")
}

pub(super) fn native_isolation(isolation: RunIsolation) -> NativeIsolation {
    match isolation {
        RunIsolation::None => NativeIsolation::Direct,
        RunIsolation::Unit => match (native_unit::runtime_dir(), native_unit::registry_dir()) {
            (Ok(runtime_dir), Ok(registry_dir)) => NativeIsolation::Unit {
                runtime_dir,
                registry_dir,
                state: Arc::new(Mutex::new(ProbeState::Unprobed)),
                probe_lock: Arc::new(Mutex::new(())),
            },
            (Err(reason), _) | (_, Err(reason)) => NativeIsolation::Refused(reason),
        },
    }
}

/// Run `probe` until it passes, then never again. `probe_lock` serializes
/// concurrent probes while keeping `state` unlocked during the probe so state
/// reads never block on a subprocess.
fn proven_once(
    state: &Mutex<ProbeState>,
    probe_lock: &Mutex<()>,
    clock: &dyn Clock,
    probe: impl FnOnce() -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let _probe_guard = probe_lock.lock().unwrap_or_else(PoisonError::into_inner);
    if *state.lock().unwrap_or_else(PoisonError::into_inner) == ProbeState::Ready {
        return Ok(());
    }
    let result = probe();
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    match result {
        Ok(()) => {
            *guard = ProbeState::Ready;
            Ok(())
        }
        Err(reason) => {
            *guard = ProbeState::Refused {
                reason: reason.clone(),
                probed_at: clock.now_monotonic(),
                refreshing: false,
            };
            Err(reason)
        }
    }
}

/// Inspect cached readiness and decide whether a refused probe is due for a
/// bounded background refresh. Returns `(state_to_report, should_refresh)`.
fn read_or_schedule_refresh(
    state: &Mutex<ProbeState>,
    now: Instant,
    interval: Duration,
    can_recover: impl FnOnce() -> bool,
) -> (Option<NativeIsolationState>, bool) {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    match &mut *guard {
        ProbeState::Unprobed => (None, false),
        ProbeState::Ready => (
            Some(NativeIsolationState {
                ready: true,
                reason: None,
            }),
            false,
        ),
        ProbeState::Refused {
            reason,
            probed_at,
            refreshing,
        } => {
            let report = Some(NativeIsolationState {
                ready: false,
                reason: Some(refusal_with_opt_out(reason.clone())),
            });
            let due = !*refreshing && now.saturating_duration_since(*probed_at) >= interval;
            if due {
                if can_recover() {
                    *refreshing = true;
                    return (report, true);
                }
                *probed_at = now;
            }
            (report, false)
        }
    }
}

fn area_dir(barge: &Barge, volume: &str, name: &str) -> std::result::Result<PathBuf, String> {
    let area = declare_area(barge, volume, name).map_err(run_error_message)?;
    match area
        .location()
        .map_err(|error| format!("cannot locate {AREA_NAMESPACE}/{name}: {error}"))?
    {
        Location::Volume(path) | Location::Fallback(path) => {
            fs::create_dir_all(&path).map_err(|error| {
                format!(
                    "cannot create {AREA_NAMESPACE}/{name} directory {}: {error}",
                    path.display()
                )
            })?;
            Ok(path)
        }
        Location::Unavailable(reason) => Err(format!(
            "area {AREA_NAMESPACE}/{name} on volume {volume:?} is unavailable: {reason}"
        )),
    }
}

impl RunManager {
    /// Whether native runs can start under the configured isolation. Under
    /// `unit` the probe runs at startup and before the first native run; once
    /// it has passed it is not repeated, and a refusal is probed again next time.
    pub(super) fn native_ready(&self) -> std::result::Result<(), String> {
        match &self.native_isolation {
            NativeIsolation::Direct => Ok(()),
            NativeIsolation::Refused(reason) => Err(refusal_with_opt_out(reason.clone())),
            NativeIsolation::Unit {
                runtime_dir,
                registry_dir,
                state,
                probe_lock,
            } => proven_once(state, probe_lock, self.clock.as_ref(), || {
                native_unit::probe(&self.host_env, runtime_dir, registry_dir, &self.private)
            })
            .map_err(refusal_with_opt_out),
        }
    }

    /// Cached native-run readiness for `GET /v1/state?runs=1`, without blocking
    /// state reads on a probe subprocess. When a previous unit probe failed and
    /// [`REFUSED_REPROBE_INTERVAL`] has elapsed, schedules one background
    /// re-probe so a recovering user manager returns to placement without a
    /// daemon restart. Returns `None` only when `unit` isolation has not been
    /// probed yet.
    pub(crate) fn native_isolation_state(&self) -> Option<NativeIsolationState> {
        match &self.native_isolation {
            NativeIsolation::Direct => Some(NativeIsolationState {
                ready: true,
                reason: None,
            }),
            NativeIsolation::Refused(reason) => Some(NativeIsolationState {
                ready: false,
                reason: Some(refusal_with_opt_out(reason.clone())),
            }),
            NativeIsolation::Unit {
                runtime_dir,
                registry_dir,
                state,
                probe_lock,
            } => {
                let (report, should_refresh) = read_or_schedule_refresh(
                    state,
                    self.clock.now_monotonic(),
                    REFUSED_REPROBE_INTERVAL,
                    || landlock::probe_abi().is_ok(),
                );
                if should_refresh {
                    let host_env = self.host_env.clone();
                    let runtime_dir = runtime_dir.clone();
                    let registry_dir = registry_dir.clone();
                    let private = self.private.clone();
                    let state_bg = Arc::clone(state);
                    let probe_lock = Arc::clone(probe_lock);
                    let clock = Arc::clone(&self.clock);
                    if thread::Builder::new()
                        .name("barged-isolation-probe".to_string())
                        .spawn(move || {
                            let _ = proven_once(&state_bg, &probe_lock, clock.as_ref(), || {
                                native_unit::probe(&host_env, &runtime_dir, &registry_dir, &private)
                            });
                        })
                        .is_err()
                    {
                        if let ProbeState::Refused { refreshing, .. } =
                            &mut *state.lock().unwrap_or_else(PoisonError::into_inner)
                        {
                            *refreshing = false;
                        }
                    }
                }
                report
            }
        }
    }

    /// The transient unit a native command runs in, or `None` when native
    /// commands run directly. Fails when native runs are refused.
    pub(super) fn native_run_unit<'a>(
        &'a self,
        name: String,
        build_root: &'a Path,
        barge: &Barge,
        volume: &str,
        cred_socket: Option<&Path>,
    ) -> std::result::Result<Option<NativeUnit<'a>>, String> {
        self.native_ready()?;
        Ok(match &self.native_isolation {
            NativeIsolation::Unit {
                runtime_dir,
                registry_dir,
                ..
            } => {
                // Recorded before the unit can start, so a daemon that restarts
                // after a crash stops it.
                if let Some(dir) = &self.state_dir {
                    transient::record_use(&dir.join(transient::NATIVE_UNIT_MARKER))?;
                }
                let mirrors_dir = area_dir(barge, volume, MIRRORS_AREA)?;
                let logs_dir = area_dir(barge, volume, LOGS_AREA)?;
                // Socket grants come only from trusted settings (the forwarded
                // login snapshot under the operator's `runs.env`) plus this
                // phase's own daemon-created credential socket. The run
                // request's environment is never consulted, so a caller cannot
                // widen its own grants.
                let mut trusted = self
                    .mode
                    .and_then(|mode| self.login_env.snapshot(mode, &self.host_env).ok())
                    .unwrap_or_default();
                trusted.extend(self.env.clone());
                let mut landlock_policy = landlock::policy_from_trusted(&trusted);
                if let Some(socket) = cred_socket {
                    landlock_policy.allow_socket(socket)?;
                }
                Some(NativeUnit {
                    host_env: &self.host_env,
                    name,
                    runtime_dir,
                    registry_dir,
                    private: &self.private,
                    extra_hidden: vec![logs_dir],
                    read_only_paths: vec![mirrors_dir],
                    build_root,
                    exec_helper: &self.exec_helper,
                    landlock: landlock_policy,
                })
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    struct TestClock {
        now: Mutex<Instant>,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: Mutex::new(Instant::now()),
            }
        }

        fn advance(&self, delta: Duration) {
            *self.now.lock().unwrap() += delta;
        }
    }

    impl Clock for TestClock {
        fn now_unix_ms(&self) -> u64 {
            1_700_000_000_000
        }

        fn now_monotonic(&self) -> Instant {
            *self.now.lock().unwrap()
        }
    }

    #[test]
    fn a_refused_probe_runs_again_and_a_passed_probe_is_not_repeated() {
        let state = Mutex::new(ProbeState::Unprobed);
        let probe_lock = Mutex::new(());
        let clock = TestClock::new();
        let runs = Cell::new(0);
        let attempt = |outcome: std::result::Result<(), String>| {
            proven_once(&state, &probe_lock, &clock, || {
                runs.set(runs.get() + 1);
                outcome
            })
        };

        assert!(attempt(Err("user manager not ready".into())).is_err());
        assert!(matches!(
            &*state.lock().unwrap(),
            ProbeState::Refused { reason, refreshing: false, .. } if reason == "user manager not ready"
        ));
        assert!(attempt(Err("still not ready".into())).is_err());
        assert!(matches!(
            &*state.lock().unwrap(),
            ProbeState::Refused { reason, refreshing: false, .. } if reason == "still not ready"
        ));
        assert_eq!(runs.get(), 2, "each refusal is probed again");

        assert!(attempt(Ok(())).is_ok());
        assert_eq!(*state.lock().unwrap(), ProbeState::Ready);
        assert!(attempt(Err("must not be probed".into())).is_ok());
        assert_eq!(runs.get(), 3, "a passed probe is not repeated");
    }

    #[test]
    fn refused_probe_refreshes_after_interval_and_recovers_to_ready() {
        let state = Mutex::new(ProbeState::Unprobed);
        let probe_lock = Mutex::new(());
        let clock = TestClock::new();

        // Initial startup probe fails transiently.
        assert!(proven_once(&state, &probe_lock, &clock, || Err(
            "user manager not ready".into()
        ))
        .is_err());

        // Before the interval elapses, state reports refused without scheduling a refresh.
        let (report, should_refresh) = read_or_schedule_refresh(
            &state,
            clock.now_monotonic(),
            REFUSED_REPROBE_INTERVAL,
            || true,
        );
        assert_eq!(report.as_ref().map(|s| s.ready), Some(false));
        assert!(!should_refresh);

        // After the interval elapses, exactly one refresh is scheduled.
        clock.advance(REFUSED_REPROBE_INTERVAL);
        let (report, should_refresh) = read_or_schedule_refresh(
            &state,
            clock.now_monotonic(),
            REFUSED_REPROBE_INTERVAL,
            || true,
        );
        assert_eq!(report.as_ref().map(|s| s.ready), Some(false));
        assert!(should_refresh);

        // Concurrent state reads while refreshing do not schedule a second probe.
        let (_, second_refresh) = read_or_schedule_refresh(
            &state,
            clock.now_monotonic(),
            REFUSED_REPROBE_INTERVAL,
            || true,
        );
        assert!(!second_refresh);

        // The background refresh succeeds: state recovers to ready without a restart.
        assert!(proven_once(&state, &probe_lock, &clock, || Ok(())).is_ok());
        let (report, should_refresh) = read_or_schedule_refresh(
            &state,
            clock.now_monotonic(),
            REFUSED_REPROBE_INTERVAL,
            || true,
        );
        assert_eq!(
            report,
            Some(NativeIsolationState {
                ready: true,
                reason: None,
            })
        );
        assert!(!should_refresh);
    }

    #[test]
    fn native_ready_refusal_names_the_explicit_opt_out() {
        let config = crate::config::RunsConfig {
            isolation: RunIsolation::Unit,
            ..crate::config::RunsConfig::default()
        };
        let mut runs = RunManager::new(
            &config,
            "test machine".into(),
            std::sync::Arc::new(crate::SystemClock),
        );
        runs.native_isolation =
            NativeIsolation::Refused("the user manager cannot apply the hide set".into());

        let refusal = runs
            .native_ready()
            .expect_err("a refused isolation cannot run");
        assert_eq!(
            refusal,
            "the user manager cannot apply the hide set; set runs.isolation to \"none\" to opt out of native isolation"
        );
        assert_eq!(
            runs.native_isolation_state(),
            Some(NativeIsolationState {
                ready: false,
                reason: Some(refusal),
            })
        );
    }
}
