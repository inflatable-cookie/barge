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

/// Expand reserved v2 place variables in a caller-provided environment value.
pub(super) fn expand_place_vars(value: &str, places: &[(&str, &str); 4]) -> String {
    let mut expanded = String::with_capacity(value.len());
    let mut cursor = 0;

    while cursor < value.len() {
        let rest = &value[cursor..];
        if !rest.starts_with('$') {
            let Some(character) = rest.chars().next() else {
                break;
            };
            expanded.push(character);
            cursor += character.len_utf8();
            continue;
        }

        let token = if let Some(braced) = rest.strip_prefix("${") {
            places.iter().find_map(|(name, path)| {
                braced
                    .strip_prefix(name)
                    .filter(|after_name| after_name.starts_with('}'))
                    .map(|_| (path, name.len() + 3))
            })
        } else {
            places.iter().find_map(|(name, path)| {
                let after_dollar = rest.strip_prefix('$')?;
                let suffix = after_dollar.strip_prefix(name)?;
                let next = suffix.as_bytes().first().copied();
                (next.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_'))
                    .then_some((path, name.len() + 1))
            })
        };

        if let Some((path, token_len)) = token {
            expanded.push_str(path);
            cursor += token_len;
        } else {
            expanded.push('$');
            cursor += 1;
        }
    }
    expanded
}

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

#[cfg(test)]
mod tests {
    use super::*;

    const PLACES: [(&str, &str); 4] = [
        ("BARGE_WORK_DIR", "/work"),
        ("BARGE_SCRATCH_DIR", "/scratch"),
        ("BARGE_CACHE_DIR", "/cache"),
        ("BARGE_SHARED_CACHE_DIR", "/shared/$BARGE_WORK_DIR"),
    ];

    #[test]
    fn expands_braced_and_unbraced_place_vars() {
        assert_eq!(
            expand_place_vars("${BARGE_SHARED_CACHE_DIR}/bun", &PLACES),
            "/shared/$BARGE_WORK_DIR/bun"
        );
        assert_eq!(
            expand_place_vars("$BARGE_SHARED_CACHE_DIR/bun", &PLACES),
            "/shared/$BARGE_WORK_DIR/bun"
        );
    }

    #[test]
    fn expands_multiple_place_vars_in_one_value() {
        assert_eq!(
            expand_place_vars("$BARGE_CACHE_DIR/a:${BARGE_WORK_DIR}/b", &PLACES),
            "/cache/a:/work/b"
        );
    }

    #[test]
    fn keeps_non_place_vars_and_unbraced_identifier_suffixes() {
        assert_eq!(
            expand_place_vars("$BARGE_CACHE_DIR_EXTRA/$OTHER_VAR", &PLACES),
            "$BARGE_CACHE_DIR_EXTRA/$OTHER_VAR"
        );
        assert_eq!(expand_place_vars("${OTHER_VAR}", &PLACES), "${OTHER_VAR}");
        assert_eq!(
            expand_place_vars("${BARGE_CACHE_DIR", &PLACES),
            "${BARGE_CACHE_DIR"
        );
        assert_eq!(expand_place_vars("trailing$", &PLACES), "trailing$");
    }

    #[test]
    fn does_not_expand_place_vars_inside_substituted_paths() {
        assert_eq!(
            expand_place_vars("${BARGE_SHARED_CACHE_DIR}/cargo", &PLACES),
            "/shared/$BARGE_WORK_DIR/cargo"
        );
    }
}
