//! Native-run isolation as `RunManager` sees it: the mode resolved from
//! `runs.isolation` when the manager is built, the startup probe's result, and
//! the unit a native command runs in. The launcher itself is in `native_unit`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::config::RunIsolation;
use crate::runs::exec::NativeUnit;
use crate::runs::{landlock, native_unit, transient, RunManager};

/// How native runs are isolated, resolved when the manager is built.
#[derive(Debug)]
pub(super) enum NativeIsolation {
    /// Native commands are barged's direct children.
    Direct,
    /// Native commands run in a transient unit. `proven` records that the
    /// isolation probe has passed; a refused probe is run again on the next use.
    Unit {
        runtime_dir: PathBuf,
        registry_dir: PathBuf,
        proven: Mutex<bool>,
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
                proven: Mutex::new(false),
            },
            (Err(reason), _) | (_, Err(reason)) => NativeIsolation::Refused(reason),
        },
    }
}

/// Run `probe` until it passes, then never again. Holding the lock while the
/// probe runs keeps concurrent native starts from probing at the same time.
fn proven_once(
    proven: &Mutex<bool>,
    probe: impl FnOnce() -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let mut proven = proven.lock().unwrap_or_else(PoisonError::into_inner);
    if !*proven {
        probe()?;
        *proven = true;
    }
    Ok(())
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
                proven,
            } => proven_once(proven, || {
                native_unit::probe(&self.host_env, runtime_dir, registry_dir, &self.private)
            })
            .map_err(refusal_with_opt_out),
        }
    }

    /// The transient unit a native command runs in, or `None` when native
    /// commands run directly. Fails when native runs are refused.
    pub(super) fn native_run_unit<'a>(
        &'a self,
        name: String,
        build_root: &'a Path,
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
                // Socket grants come only from trusted settings: the
                // forwarded login snapshot under the operator's
                // `runs.env`. The run request's environment is never
                // consulted, so a caller cannot widen its own grants.
                // The snapshot is cached and was already taken to build
                // the run environment; a failure here leaves no grants.
                let mut trusted = self
                    .mode
                    .and_then(|mode| self.login_env.snapshot(mode, &self.host_env).ok())
                    .unwrap_or_default();
                trusted.extend(self.env.clone());
                let landlock_policy = landlock::policy_from_trusted(&trusted, &self.host_env.home);
                Some(NativeUnit {
                    host_env: &self.host_env,
                    name,
                    runtime_dir,
                    registry_dir,
                    private: &self.private,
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
        let proven = Mutex::new(false);
        let runs = Cell::new(0);
        let attempt = |outcome: std::result::Result<(), String>| {
            proven_once(&proven, || {
                runs.set(runs.get() + 1);
                outcome
            })
        };

        assert!(attempt(Err("user manager not ready".into())).is_err());
        assert!(attempt(Err("still not ready".into())).is_err());
        assert_eq!(runs.get(), 2, "each refusal is probed again");

        assert!(attempt(Ok(())).is_ok());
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
    }
}
