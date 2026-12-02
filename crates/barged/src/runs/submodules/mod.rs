//! Materialisation of gitlinked submodules for version 2 remote runs.
//!
//! Fetches exact gitlinked commits into per-URL bare mirrors in `barged/mirrors`,
//! enforces a depth cap and per-run fetched-byte cap, resolves relative URLs
//! against network `source.repo` URLs, and checks out each submodule at its
//! recorded commit using the run's Prepare-phase Git config and credential relay.

mod checkout;
mod fetch;
mod url;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use barge::{Barge, Hold, Mode};

use crate::runs::exec::HostEnv;
use crate::runs::git::{self, mirror_dir};
use crate::runs::git_credentials::SecretRedactor;
use crate::runs::registry::RunRegistry;
use crate::runs::{declare_area, ensure_adopted_root, MIRRORS_AREA};

use checkout::checkout_submodule;
use fetch::fetch_into_mirror;
pub(crate) use url::{normalize_mirror_url, redact_url_credentials};
use url::{
    read_gitlinks, read_gitmodules_urls, resolve_submodule_url as resolve_url, validate_git_url,
    validate_rel_submodule_path, Gitlink,
};

/// Maximum nesting depth for recursive submodule materialisation (1..=4 allowed).
pub(super) const MAX_SUBMODULE_DEPTH: usize = 4;

/// Mirror directories and shared holds retained for the run's container phases.
#[derive(Default)]
pub(super) struct MaterializedSubmodules {
    pub(super) mirror_dirs: Vec<PathBuf>,
    _holds: Vec<Hold>,
}

/// Failure modes while materialising submodules before `prepare`.
pub(super) enum SubmoduleFailure {
    Cancelled,
    BudgetExpired,
    Failed(String),
}

pub(super) struct MaterializeConfig<'a> {
    pub(super) barge: &'a Barge,
    pub(super) volume: &'a str,
    pub(super) host: &'a HostEnv,
    pub(super) registry: &'a RunRegistry,
    pub(super) source_repo: &'a str,
    pub(super) checkout_dir: &'a std::path::Path,
    pub(super) git_env: &'a BTreeMap<String, String>,
    pub(super) rewrite_hosts: &'a [String],
    pub(super) max_submodule_bytes: u64,
    pub(super) started: Instant,
    pub(super) total_budget: Duration,
    pub(super) cancelled: &'a Arc<AtomicBool>,
    pub(super) redactor: &'a SecretRedactor,
}

struct MaterializeState<'a> {
    cfg: MaterializeConfig<'a>,
    fetched_bytes: u64,
    /// Shared holds kept once per normalised mirror root for the rest of the run.
    held_mirrors: BTreeMap<String, (PathBuf, Hold)>,
}

/// Materialise every gitlink in `cfg.checkout_dir`, recursing up to [`MAX_SUBMODULE_DEPTH`].
pub(super) fn materialize_submodules(
    cfg: MaterializeConfig<'_>,
) -> std::result::Result<MaterializedSubmodules, SubmoduleFailure> {
    let checkout_dir = cfg.checkout_dir;
    let source_repo = cfg.source_repo;
    let mut state = MaterializeState {
        cfg,
        fetched_bytes: 0,
        held_mirrors: BTreeMap::new(),
    };
    materialize_dir(&mut state, checkout_dir, source_repo, 1)?;

    let mut mirror_dirs = Vec::new();
    let mut holds = Vec::new();
    for (_id, (root_path, hold)) in state.held_mirrors {
        mirror_dirs.push(mirror_dir(&root_path));
        holds.push(hold);
    }
    Ok(MaterializedSubmodules {
        mirror_dirs,
        _holds: holds,
    })
}

fn check_budget(state: &MaterializeState<'_>) -> std::result::Result<(), SubmoduleFailure> {
    if state
        .cfg
        .cancelled
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return Err(SubmoduleFailure::Cancelled);
    }
    if state.cfg.started.elapsed() >= state.cfg.total_budget {
        return Err(SubmoduleFailure::BudgetExpired);
    }
    Ok(())
}

fn materialize_dir(
    state: &mut MaterializeState<'_>,
    dir: &std::path::Path,
    parent_repo_url: &str,
    depth: usize,
) -> std::result::Result<(), SubmoduleFailure> {
    check_budget(state)?;
    let gitlinks = read_gitlinks(state.cfg.host, dir).map_err(|error| {
        let safe_parent = redact_url_credentials(parent_repo_url);
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot inspect gitlinks for {safe_parent}: {error}"
        )))
    })?;
    if gitlinks.is_empty() {
        return Ok(());
    }
    if depth > MAX_SUBMODULE_DEPTH {
        let sample = gitlinks
            .first()
            .map(|link| link.path.as_str())
            .unwrap_or("<unknown>");
        let safe_parent = redact_url_credentials(parent_repo_url);
        return Err(SubmoduleFailure::Failed(state.cfg.redactor.redact_str(
            &format!(
                "submodule {sample:?} ({safe_parent}) exceeds maximum submodule nesting depth of {MAX_SUBMODULE_DEPTH}"
            ),
        )));
    }

    let gitmodules_urls = read_gitmodules_urls(state.cfg.host, dir).map_err(|error| {
        let safe_parent = redact_url_credentials(parent_repo_url);
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot read .gitmodules for {safe_parent}: {error}"
        )))
    })?;

    for link in gitlinks {
        check_budget(state)?;
        materialize_one(state, dir, parent_repo_url, depth, &link, &gitmodules_urls)?;
    }
    Ok(())
}

fn materialize_one(
    state: &mut MaterializeState<'_>,
    parent_dir: &std::path::Path,
    parent_repo_url: &str,
    depth: usize,
    link: &Gitlink,
    gitmodules_urls: &BTreeMap<String, String>,
) -> std::result::Result<(), SubmoduleFailure> {
    validate_rel_submodule_path(&link.path).map_err(|error| {
        SubmoduleFailure::Failed(format!("invalid submodule path {:?}: {error}", link.path))
    })?;
    git::validate_commit_sha(&link.oid).map_err(|error| {
        SubmoduleFailure::Failed(format!(
            "invalid gitlink commit for submodule {:?}: {error}",
            link.path
        ))
    })?;

    let raw_url = gitmodules_urls
        .get(&link.path)
        .map(String::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            SubmoduleFailure::Failed(format!(
                "submodule {:?} has no URL entry in .gitmodules",
                link.path
            ))
        })?;

    let resolved_url = resolve_url(parent_repo_url, raw_url).map_err(|error| {
        let safe_raw = redact_url_credentials(raw_url);
        SubmoduleFailure::Failed(
            state
                .cfg
                .redactor
                .redact_str(&format!("submodule {:?} ({safe_raw}): {error}", link.path)),
        )
    })?;
    validate_git_url(&resolved_url).map_err(|error| {
        let safe_url = redact_url_credentials(&resolved_url);
        SubmoduleFailure::Failed(
            state
                .cfg
                .redactor
                .redact_str(&format!("submodule {:?} ({safe_url}): {error}", link.path)),
        )
    })?;

    let safe_url = redact_url_credentials(&resolved_url);
    let normalized = normalize_mirror_url(&resolved_url, state.cfg.rewrite_hosts);
    let root_id = format!("submirror-{}", git::repo_hash(&normalized));

    let mirror_root_path = ensure_mirror_has_commit(
        state,
        &root_id,
        &link.path,
        &resolved_url,
        &safe_url,
        &link.oid,
    )?;

    let sub_dir = parent_dir.join(&link.path);
    checkout_submodule(
        state.cfg.host,
        parent_dir,
        &link.path,
        &sub_dir,
        &mirror_dir(&mirror_root_path),
        &safe_url,
        &link.oid,
    )
    .map_err(|error| {
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot check out submodule {:?} ({safe_url}) at {}: {error}",
            link.path, link.oid
        )))
    })?;

    materialize_dir(state, &sub_dir, &resolved_url, depth + 1)
}

/// Ensure the bare mirror for `root_id` holds `oid` and that `state.held_mirrors`
/// holds one `Mode::Shared` lock on it without self-deadlocking when two gitlinks
/// in the same run normalise to the same mirror root.
fn ensure_mirror_has_commit(
    state: &mut MaterializeState<'_>,
    root_id: &str,
    sub_path: &str,
    resolved_url: &str,
    safe_url: &str,
    oid: &str,
) -> std::result::Result<PathBuf, SubmoduleFailure> {
    let mirrors_area = declare_area(state.cfg.barge, state.cfg.volume, MIRRORS_AREA)
        .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;
    let mirror_root = ensure_adopted_root(&mirrors_area, root_id, "submirror")
        .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;

    if !state.held_mirrors.contains_key(root_id) {
        let shared_hold = mirrors_area
            .hold(&mirror_root.id, Mode::Shared)
            .map_err(|error| {
                SubmoduleFailure::Failed(format!(
                    "cannot hold submodule mirror for {sub_path:?} ({safe_url}): {error}"
                ))
            })?;
        state
            .held_mirrors
            .insert(root_id.to_owned(), (mirror_root.path.clone(), shared_hold));
    }

    let present = git::commits_present(
        state.cfg.host,
        &mirror_root.path,
        std::slice::from_ref(&oid.to_owned()),
    )
    .map_err(|error| {
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot inspect mirror for submodule {sub_path:?} ({safe_url}): {error}"
        )))
    })?;

    if !present.iter().any(|found| found == oid) {
        // Release this process's own Shared hold before acquiring Mode::Exclusive so
        // `flock(LOCK_EX)` cannot deadlock against another fd held by the same process.
        state.held_mirrors.remove(root_id);

        {
            let mirror_mutex = state.cfg.registry.mirror_lock(root_id);
            let _mirror_guard = mirror_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let refreshed = ensure_adopted_root(&mirrors_area, root_id, "submirror")
                .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;
            let _exclusive_hold =
                mirrors_area
                    .hold(&refreshed.id, Mode::Exclusive)
                    .map_err(|error| {
                        SubmoduleFailure::Failed(format!(
                            "cannot hold submodule mirror for {sub_path:?} ({safe_url}): {error}"
                        ))
                    })?;

            let recheck = git::commits_present(
                state.cfg.host,
                &refreshed.path,
                std::slice::from_ref(&oid.to_owned()),
            )
            .map_err(|error| {
                SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
                    "cannot inspect mirror for submodule {sub_path:?} ({safe_url}): {error}"
                )))
            })?;

            if !recheck.iter().any(|found| found == oid) {
                fetch_into_mirror(
                    state,
                    &refreshed.path,
                    sub_path,
                    resolved_url,
                    safe_url,
                    oid,
                )?;
            }
        }

        let refreshed = ensure_adopted_root(&mirrors_area, root_id, "submirror")
            .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;
        let shared_hold = mirrors_area
            .hold(&refreshed.id, Mode::Shared)
            .map_err(|error| {
                SubmoduleFailure::Failed(format!(
                    "cannot hold submodule mirror for {sub_path:?} ({safe_url}): {error}"
                ))
            })?;
        state
            .held_mirrors
            .insert(root_id.to_owned(), (refreshed.path.clone(), shared_hold));
        return Ok(refreshed.path);
    }

    Ok(mirror_root.path)
}
