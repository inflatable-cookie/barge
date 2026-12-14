//! Native-run isolation as `RunManager` sees it: the mode resolved from
//! `runs.isolation` when the manager is built, the startup probe's result, and
//! the unit a native command runs in. The launcher itself is in `native_unit`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::config::RunIsolation;
use crate::runs::exec::NativeUnit;
use crate::runs::{native_unit, transient, RunManager};

/// How native runs are isolated, resolved when the manager is built.
#[derive(Debug)]
pub(super) enum NativeIsolation {
    /// Native commands are barged's direct children.
    Direct,
    /// Native commands run in a transient unit. `probed` keeps the startup
    /// probe's result, taken once.
    Unit {
        runtime_dir: PathBuf,
        registry_dir: PathBuf,
        probed: OnceLock<std::result::Result<(), String>>,
    },
    /// Native runs are refused, for this reason.
    Refused(String),
}

pub(super) fn native_isolation(isolation: RunIsolation) -> NativeIsolation {
    match isolation {
        RunIsolation::None => NativeIsolation::Direct,
        RunIsolation::Unit => match (native_unit::runtime_dir(), native_unit::registry_dir()) {
            (Ok(runtime_dir), Ok(registry_dir)) => NativeIsolation::Unit {
                runtime_dir,
                registry_dir,
                probed: OnceLock::new(),
            },
            (Err(reason), _) | (_, Err(reason)) => NativeIsolation::Refused(reason),
        },
    }
}

impl RunManager {
    /// Whether native runs can start under the configured isolation. Under
    /// `unit` the isolation probe runs once, at first use, and its result is kept.
    pub(super) fn native_ready(&self) -> std::result::Result<(), String> {
        match &self.native_isolation {
            NativeIsolation::Direct => Ok(()),
            NativeIsolation::Refused(reason) => Err(reason.clone()),
            NativeIsolation::Unit {
                runtime_dir,
                registry_dir,
                probed,
            } => probed
                .get_or_init(|| {
                    native_unit::probe(&self.host_env, runtime_dir, registry_dir, &self.private)
                })
                .clone(),
        }
    }

    pub(super) fn native_is_unit(&self) -> bool {
        matches!(self.native_isolation, NativeIsolation::Unit { .. })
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
                Some(NativeUnit {
                    host_env: &self.host_env,
                    name,
                    runtime_dir,
                    registry_dir,
                    private: &self.private,
                    build_root,
                    exec_helper: &self.exec_helper,
                })
            }
            _ => None,
        })
    }
}
