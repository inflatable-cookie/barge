//! Materialisation of gitlinked submodules for version 2 remote runs.
//!
//! Fetches exact gitlinked commits into per-URL bare mirrors in `barged/mirrors`,
//! enforces a depth cap and per-run fetched-byte cap, resolves relative URLs
//! against network `source.repo` URLs, and checks out each submodule at its
//! recorded commit using the run's Prepare-phase Git config and credential relay.

mod checkout;
mod fetch;
mod url;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use barge::{Area, Barge, ErrorKind, Hold, Mode};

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

/// Poll step while waiting on contended mirror locks or mutexes.
const MIRROR_HOLD_POLL_STEP: Duration = Duration::from_millis(20);

/// Consecutive transient `UnknownState` errors tolerated from `try_hold_once`
/// while another thread or process briefly replaces a lock file.
const MAX_TRANSIENT_HOLD_RETRIES: u32 = 5;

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

fn sleep_for_hold_retry(state: &MaterializeState<'_>) -> std::result::Result<(), SubmoduleFailure> {
    check_budget(state)?;
    let remaining = state
        .cfg
        .total_budget
        .saturating_sub(state.cfg.started.elapsed());
    if remaining.is_zero() {
        return Err(SubmoduleFailure::BudgetExpired);
    }
    std::thread::sleep(remaining.min(MIRROR_HOLD_POLL_STEP));
    check_budget(state)
}

fn lock_mirror_mutex_with_budget<'a>(
    state: &MaterializeState<'_>,
    mutex: &'a Mutex<()>,
) -> std::result::Result<MutexGuard<'a, ()>, SubmoduleFailure> {
    loop {
        check_budget(state)?;
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => sleep_for_hold_retry(state)?,
        }
    }
}

fn hold_mirror_with_budget(
    state: &MaterializeState<'_>,
    mirrors_area: &Area,
    root_id: &str,
    mode: Mode,
    context: &str,
) -> std::result::Result<(PathBuf, Hold), SubmoduleFailure> {
    let mut transient_errors = 0_u32;
    loop {
        check_budget(state)?;
        let mirror_root = ensure_adopted_root(mirrors_area, root_id, "submirror")
            .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;
        match mirrors_area.try_hold_once(&mirror_root.id, mode) {
            Ok(Some(hold)) => return Ok((mirror_root.path, hold)),
            Ok(None) => {
                transient_errors = 0;
                sleep_for_hold_retry(state)?;
            }
            Err(error)
                if error.kind() == ErrorKind::UnknownState
                    && transient_errors < MAX_TRANSIENT_HOLD_RETRIES =>
            {
                transient_errors += 1;
                sleep_for_hold_retry(state)?;
            }
            Err(error) => {
                return Err(SubmoduleFailure::Failed(format!(
                    "cannot hold submodule mirror for {context}: {error}"
                )));
            }
        }
    }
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
/// holds one `Mode::Shared` lock on it without blocking past `cancelled` /
/// `total_budget` or deadlocking across concurrent runs.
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
    let context = format!("{sub_path:?} ({safe_url})");

    let mirror_path = if let Some((existing_path, _)) = state.held_mirrors.get(root_id) {
        existing_path.clone()
    } else {
        let (path, shared_hold) =
            hold_mirror_with_budget(state, &mirrors_area, root_id, Mode::Shared, &context)?;
        state
            .held_mirrors
            .insert(root_id.to_owned(), (path.clone(), shared_hold));
        path
    };

    let present = git::commits_present(
        state.cfg.host,
        &mirror_path,
        std::slice::from_ref(&oid.to_owned()),
    )
    .map_err(|error| {
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot inspect mirror for submodule {sub_path:?} ({safe_url}): {error}"
        )))
    })?;

    if !present.iter().any(|found| found == oid) {
        // Drop EVERY shared mirror hold kept by this run before waiting on
        // `mirror_mutex` or `Mode::Exclusive`, then re-acquire shared holds in
        // sorted `root_id` order once the fetch completes so concurrent runs
        // cannot deadlock on AB-BA mirror lock cycles.
        let mut to_reacquire: BTreeSet<String> = state.held_mirrors.keys().cloned().collect();
        to_reacquire.insert(root_id.to_owned());
        state.held_mirrors.clear();

        {
            let mirror_mutex = state.cfg.registry.mirror_lock(root_id);
            let _mirror_guard = lock_mirror_mutex_with_budget(state, &mirror_mutex)?;
            let (refreshed_path, _exclusive_hold) =
                hold_mirror_with_budget(state, &mirrors_area, root_id, Mode::Exclusive, &context)?;

            let recheck = git::commits_present(
                state.cfg.host,
                &refreshed_path,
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
                    &refreshed_path,
                    sub_path,
                    resolved_url,
                    safe_url,
                    oid,
                )?;
            }
        }

        let mut target_mirror_path = None;
        for held_id in to_reacquire {
            let hold_ctx = if held_id == root_id {
                context.as_str()
            } else {
                held_id.as_str()
            };
            let (path, shared_hold) =
                hold_mirror_with_budget(state, &mirrors_area, &held_id, Mode::Shared, hold_ctx)?;
            if held_id == root_id {
                target_mirror_path = Some(path.clone());
            }
            state.held_mirrors.insert(held_id, (path, shared_hold));
        }
        return Ok(target_mirror_path.unwrap_or(mirror_path));
    }

    Ok(mirror_path)
}
