//! What no run container may see: the control socket, which is how a caller
//! proves it is on this machine, and the daemon's state, config and key.
//!
//! Containers run as the daemon's uid, so anything mounted into one is theirs.
//! Every mount is checked as the container is built, because some come from
//! what the host's toolchain directories hold at that moment.

use std::path::{Path, PathBuf};

use barge_containers::BindMount;

use crate::config::resolved_path;
use crate::Error;

#[derive(Debug, Clone, Default)]
pub(crate) struct PrivatePaths {
    /// Nothing inside the state directory is mounted, and nothing holding it.
    state: Option<PathBuf>,
    /// Files and directories no mount may carry in.
    held: Vec<PathBuf>,
}

impl PrivatePaths {
    pub(crate) fn new(state: PathBuf, held: Vec<PathBuf>) -> Self {
        Self {
            state: Some(state),
            held,
        }
    }

    /// Refuse a container whose mounts would expose a private path.
    pub(crate) fn check(&self, mounts: &[BindMount]) -> Result<(), Error> {
        let state = self.state.as_deref().map(resolved_path);
        let held: Vec<PathBuf> = state
            .iter()
            .cloned()
            .chain(self.held.iter().map(|path| resolved_path(path)))
            .collect();
        for mount in mounts {
            let source = resolved_path(&mount.source);
            let inside_state = state.as_ref().filter(|state| source.starts_with(state));
            if let Some(private) = held
                .iter()
                .find(|private| private.starts_with(&source))
                .or(inside_state)
            {
                return Err(refusal(&mount.source, private));
            }
        }
        Ok(())
    }
}

fn refusal(source: &Path, private: &Path) -> Error {
    Error::new(format!(
        "refusing to mount {} into a run container: it would expose barged's {}; move that outside what runs mount",
        source.display(),
        private.display()
    ))
}
