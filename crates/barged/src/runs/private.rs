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
    /// Directories no mount may hold, or come from inside.
    trees: Vec<PathBuf>,
    /// Files no mount may carry in.
    files: Vec<PathBuf>,
}

impl PrivatePaths {
    pub(crate) fn new(trees: Vec<PathBuf>, files: Vec<PathBuf>) -> Self {
        Self { trees, files }
    }

    /// Paths to hide from an isolated native run.
    #[cfg(any(target_os = "linux", test))]
    pub(super) fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.trees.iter().chain(&self.files)
    }

    /// Refuse a container whose mounts would expose a private path.
    pub(crate) fn check(&self, mounts: &[BindMount]) -> Result<(), Error> {
        let resolve = |paths: &[PathBuf]| -> Vec<PathBuf> {
            paths.iter().map(|path| resolved_path(path)).collect()
        };
        let (trees, files) = (resolve(&self.trees), resolve(&self.files));
        for mount in mounts {
            let source = resolved_path(&mount.source);
            let overlapped = trees
                .iter()
                .find(|tree| tree.starts_with(&source) || source.starts_with(tree));
            let carried = files.iter().find(|file| file.starts_with(&source));
            if let Some(private) = overlapped.or(carried) {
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
