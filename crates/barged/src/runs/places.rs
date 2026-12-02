use std::fs;
use std::path::{Path, PathBuf};

use barge::{Barge, Hold, Mode};
use tempfile::TempDir;

use super::{declare_area, ensure_adopted_root, StageFailure};

const SHARED_CACHE_AREA: &str = "shared-cache";
const SHARED_CACHE_ROOT: &str = "shared";

/// Generic places held for both phases of a version 2 run.
#[derive(Debug)]
pub(super) struct RunPlaces {
    pub(super) scratch: TempDir,
    cache: PathBuf,
    shared_cache: PathBuf,
    _shared_hold: Hold,
}

pub(super) const PLACE_VARS: [&str; 4] = [
    "BARGE_WORK_DIR",
    "BARGE_SCRATCH_DIR",
    "BARGE_CACHE_DIR",
    "BARGE_SHARED_CACHE_DIR",
];

impl RunPlaces {
    pub(super) fn create(
        barge: &Barge,
        volume: &str,
        build_root: &Path,
    ) -> Result<Self, StageFailure> {
        let area = declare_area(barge, volume, SHARED_CACHE_AREA)
            .map_err(StageFailure::sync_from_run_error)?;
        let root = ensure_adopted_root(&area, SHARED_CACHE_ROOT, "shared-cache")
            .map_err(StageFailure::sync_from_run_error)?;
        let hold = area
            .try_hold(&root.id, Mode::Shared)
            .map_err(|error| StageFailure::sync(format!("cannot hold shared run cache: {error}")))?
            .ok_or_else(|| StageFailure::sync("shared run cache is exclusively held"))?;

        let cache = build_root.join("cache");
        let shared_cache = root.path.join("cache");
        for dir in [&cache, &shared_cache] {
            fs::create_dir_all(dir).map_err(|error| {
                StageFailure::sync(format!(
                    "cannot create run cache {}: {error}",
                    dir.display()
                ))
            })?;
        }
        let scratch = tempfile::Builder::new()
            .prefix("scratch-")
            .tempdir_in(build_root)
            .map_err(|error| {
                StageFailure::sync(format!(
                    "cannot create run scratch under {}: {error}",
                    build_root.display()
                ))
            })?;
        Ok(Self {
            scratch,
            cache,
            shared_cache,
            _shared_hold: hold,
        })
    }

    pub(super) fn directories<'a>(&'a self, checkout: &'a Path) -> [&'a Path; 4] {
        [
            checkout,
            self.scratch.path(),
            &self.cache,
            &self.shared_cache,
        ]
    }
}
