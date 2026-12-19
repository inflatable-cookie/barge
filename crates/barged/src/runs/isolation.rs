//! Native-run isolation as `RunManager` sees it: the mode resolved from
//! `runs.isolation` when the manager is built, the startup probe's result, and
//! the unit a native command runs in. The launcher itself is in `native_unit`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use barge::{Barge, Location};
use barge_machine::NativeIsolationState;

use crate::config::RunIsolation;
use crate::runs::exec::NativeUnit;
use crate::runs::{
    declare_area, landlock, native_unit, run_error_message, transient, RunManager, AREA_NAMESPACE,
    LOGS_AREA, MIRRORS_AREA,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProbeState {
    Unprobed,
    Ready,
    Refused(String),
}

/// How native runs are isolated, resolved when the manager is built.
#[derive(Debug)]
pub(super) enum NativeIsolation {
    /// Native commands are barged's direct children.
    Direct,
    /// Native commands run in a transient unit. `state` records the last probe
    /// outcome; once ready it is not repeated, and a refusal is probed again on
    /// the next native start.
    Unit {
        runtime_dir: PathBuf,
        registry_dir: PathBuf,
        state: Mutex<ProbeState>,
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
                state: Mutex::new(ProbeState::Unprobed),
            },
            (Err(reason), _) | (_, Err(reason)) => NativeIsolation::Refused(reason),
        },
    }
}

/// Run `probe` until it passes, then never again. Holding the lock while the
/// probe runs keeps concurrent native starts from probing at the same time.
fn proven_once(
    state: &Mutex<ProbeState>,
    probe: impl FnOnce() -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    if *guard == ProbeState::Ready {
        return Ok(());
    }
    match probe() {
        Ok(()) => {
            *guard = ProbeState::Ready;
            Ok(())
        }
        Err(reason) => {
            *guard = ProbeState::Refused(reason.clone());
            Err(reason)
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
            } => proven_once(state, || {
                native_unit::probe(&self.host_env, runtime_dir, registry_dir, &self.private)
            })
            .map_err(refusal_with_opt_out),
        }
    }

    /// Cached native-run readiness for `GET /v1/state?runs=1`, without spawning
    /// a probe subprocess on state reads. Returns `None` only when `unit`
    /// isolation has not been probed yet.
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
            NativeIsolation::Unit { state, .. } => {
                match &*state.lock().unwrap_or_else(PoisonError::into_inner) {
                    ProbeState::Unprobed => None,
                    ProbeState::Ready => Some(NativeIsolationState {
                        ready: true,
                        reason: None,
                    }),
                    ProbeState::Refused(reason) => Some(NativeIsolationState {
                        ready: false,
                        reason: Some(refusal_with_opt_out(reason.clone())),
                    }),
                }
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

    #[test]
    fn a_refused_probe_runs_again_and_a_passed_probe_is_not_repeated() {
        let state = Mutex::new(ProbeState::Unprobed);
        let runs = Cell::new(0);
        let attempt = |outcome: std::result::Result<(), String>| {
            proven_once(&state, || {
                runs.set(runs.get() + 1);
                outcome
            })
        };

        assert!(attempt(Err("user manager not ready".into())).is_err());
        assert_eq!(
            *state.lock().unwrap(),
            ProbeState::Refused("user manager not ready".into())
        );
        assert!(attempt(Err("still not ready".into())).is_err());
        assert_eq!(
            *state.lock().unwrap(),
            ProbeState::Refused("still not ready".into())
        );
        assert_eq!(runs.get(), 2, "each refusal is probed again");

        assert!(attempt(Ok(())).is_ok());
        assert_eq!(*state.lock().unwrap(), ProbeState::Ready);
        assert!(attempt(Err("must not be probed".into())).is_ok());
        assert_eq!(runs.get(), 3, "a passed probe is not repeated");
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
