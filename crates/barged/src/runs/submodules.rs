//! Materialisation of gitlinked submodules for version 2 remote runs.
//!
//! Fetches exact gitlinked commits into per-URL bare mirrors in `barged/mirrors`,
//! enforces a depth cap and per-run fetched-byte cap, resolves relative URLs
//! against network `source.repo` URLs, and checks out each submodule at its
//! recorded commit using the run's Prepare-phase Git config and credential relay.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use barge::{Barge, Hold, Mode};

use crate::runs::exec::HostEnv;
use crate::runs::git::{self, git_command, git_stdout, mirror_dir, run_git};
use crate::runs::git_credentials::SecretRedactor;
use crate::runs::registry::RunRegistry;
use crate::runs::{declare_area, ensure_adopted_root, MIRRORS_AREA};
use crate::{Error, Result};

/// Maximum nesting depth for recursive submodule materialisation (1..=4 allowed).
pub(super) const MAX_SUBMODULE_DEPTH: usize = 4;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_STDERR_BYTES: u64 = 64 * 1024;

/// Holds and mirror directories retained for the lifetime of a run that
/// materialised submodules.
#[derive(Debug, Default)]
pub(super) struct MaterializedSubmodules {
    pub(super) mirror_dirs: Vec<PathBuf>,
    _holds: Vec<Hold>,
}

/// Failure modes of submodule materialisation.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub(super) checkout_dir: &'a Path,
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
    held_mirrors: BTreeMap<String, (PathBuf, Hold)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Gitlink {
    oid: String,
    path: String,
}

/// Materialise all gitlinked submodules under `checkout_dir`, recursing up to
/// [`MAX_SUBMODULE_DEPTH`].
pub(super) fn materialize_submodules(
    cfg: MaterializeConfig<'_>,
) -> std::result::Result<MaterializedSubmodules, SubmoduleFailure> {
    let checkout_dir = cfg.checkout_dir.to_path_buf();
    let source_repo = cfg.source_repo.to_string();
    let mut state = MaterializeState {
        cfg,
        fetched_bytes: 0,
        held_mirrors: BTreeMap::new(),
    };
    materialize_dir(&mut state, &checkout_dir, &source_repo, 0)?;

    let mut mirror_dirs = Vec::with_capacity(state.held_mirrors.len());
    let mut holds = Vec::with_capacity(state.held_mirrors.len());
    for (_, (path, hold)) in state.held_mirrors {
        mirror_dirs.push(path);
        holds.push(hold);
    }
    Ok(MaterializedSubmodules {
        mirror_dirs,
        _holds: holds,
    })
}

fn check_budget(state: &MaterializeState<'_>) -> std::result::Result<(), SubmoduleFailure> {
    if state.cfg.cancelled.load(Ordering::SeqCst) {
        return Err(SubmoduleFailure::Cancelled);
    }
    if state.cfg.started.elapsed() >= state.cfg.total_budget {
        return Err(SubmoduleFailure::BudgetExpired);
    }
    Ok(())
}

fn materialize_dir(
    state: &mut MaterializeState<'_>,
    dir: &Path,
    parent_repo_url: &str,
    depth: usize,
) -> std::result::Result<(), SubmoduleFailure> {
    check_budget(state)?;

    let gitlinks = read_gitlinks(state.cfg.host, dir).map_err(|error| {
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot inspect gitlinks in {}: {error}",
            dir.display()
        )))
    })?;
    if gitlinks.is_empty() {
        return Ok(());
    }

    if depth >= MAX_SUBMODULE_DEPTH {
        let first = &gitlinks[0].path;
        let safe_parent = redact_url_credentials(parent_repo_url);
        return Err(SubmoduleFailure::Failed(state.cfg.redactor.redact_str(
            &format!(
                "submodule {first:?} ({safe_parent}) exceeds maximum submodule nesting depth of {MAX_SUBMODULE_DEPTH}"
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
    parent_dir: &Path,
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

    let resolved_url = resolve_submodule_url(parent_repo_url, raw_url).map_err(|error| {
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

    let mirrors_area = declare_area(state.cfg.barge, state.cfg.volume, MIRRORS_AREA)
        .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;
    let mirror_root = ensure_adopted_root(&mirrors_area, &root_id, "submirror")
        .map_err(|error| SubmoduleFailure::Failed(format!("{error:?}")))?;

    {
        let mirror_mutex = state.cfg.registry.mirror_lock(&root_id);
        let _mirror_guard = mirror_mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _exclusive_hold = mirrors_area
            .hold(&mirror_root.id, Mode::Exclusive)
            .map_err(|error| {
                SubmoduleFailure::Failed(format!(
                    "cannot hold submodule mirror for {:?} ({safe_url}): {error}",
                    link.path
                ))
            })?;

        let present = git::commits_present(
            state.cfg.host,
            &mirror_root.path,
            std::slice::from_ref(&link.oid),
        )
        .map_err(|error| {
            SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
                "cannot inspect mirror for submodule {:?} ({safe_url}): {error}",
                link.path
            )))
        })?;

        if !present.contains(&link.oid) {
            fetch_into_mirror(
                state,
                &mirror_root.path,
                &link.path,
                &resolved_url,
                &safe_url,
                &link.oid,
            )?;
        }
    }

    if let std::collections::btree_map::Entry::Vacant(entry) = state.held_mirrors.entry(root_id) {
        let shared_hold = mirrors_area
            .hold(&mirror_root.id, Mode::Shared)
            .map_err(|error| {
                SubmoduleFailure::Failed(format!(
                    "cannot hold submodule mirror for {:?} ({safe_url}): {error}",
                    link.path
                ))
            })?;
        entry.insert((mirror_root.path.clone(), shared_hold));
    }

    let sub_dir = parent_dir.join(&link.path);
    checkout_submodule(
        state.cfg.host,
        parent_dir,
        &link.path,
        &sub_dir,
        &mirror_dir(&mirror_root.path),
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

fn fetch_into_mirror(
    state: &mut MaterializeState<'_>,
    mirror_root: &Path,
    sub_path: &str,
    resolved_url: &str,
    safe_url: &str,
    oid: &str,
) -> std::result::Result<(), SubmoduleFailure> {
    if state.fetched_bytes >= state.cfg.max_submodule_bytes {
        return Err(SubmoduleFailure::Failed(format!(
            "submodule {sub_path:?} ({safe_url}) exceeds max_submodule_bytes limit of {} bytes",
            state.cfg.max_submodule_bytes
        )));
    }
    let object_format = (oid.len() == 64).then_some("sha256");
    let mirror = git::ensure_bare_mirror_with_format(state.cfg.host, mirror_root, object_format)
        .map_err(|error| {
            SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
                "cannot prepare mirror for submodule {sub_path:?} ({safe_url}): {error}"
            )))
        })?;

    let objects_dir = mirror.join("objects");
    let before_bytes = dir_apparent_bytes(&objects_dir);
    let remaining_cap = state
        .cfg
        .max_submodule_bytes
        .saturating_sub(state.fetched_bytes);

    let first_attempt = run_bounded_fetch(
        state.cfg.host,
        &mirror,
        state.cfg.git_env,
        &["fetch", "--no-tags", "--depth=1", "--", resolved_url, oid],
        &objects_dir,
        before_bytes,
        remaining_cap,
        state.cfg.started,
        state.cfg.total_budget,
        state.cfg.cancelled,
        sub_path,
        safe_url,
        state.cfg.redactor,
    );

    if let Err(FetchOutcome::Submodule(failure)) = first_attempt {
        return Err(failure);
    }

    if let Err(FetchOutcome::GitFailed(detail)) = first_attempt {
        if server_refuses_unadvertised(&detail) {
            let current_delta = dir_apparent_bytes(&objects_dir).saturating_sub(before_bytes);
            let retry_remaining = remaining_cap.saturating_sub(current_delta);
            let retry = run_bounded_fetch(
                state.cfg.host,
                &mirror,
                state.cfg.git_env,
                &[
                    "fetch",
                    "--no-tags",
                    "--",
                    resolved_url,
                    "refs/heads/*:refs/barge-sub-heads/*",
                ],
                &objects_dir,
                before_bytes,
                retry_remaining,
                state.cfg.started,
                state.cfg.total_budget,
                state.cfg.cancelled,
                sub_path,
                safe_url,
                state.cfg.redactor,
            );
            if let Err(failure) = retry {
                let reason = match failure {
                    FetchOutcome::Submodule(f) => return Err(f),
                    FetchOutcome::GitFailed(msg) => msg,
                };
                return Err(SubmoduleFailure::Failed(state.cfg.redactor.redact_str(
                    &format!("failed to fetch submodule {sub_path:?} ({safe_url}): {reason}"),
                )));
            }
        } else {
            return Err(SubmoduleFailure::Failed(state.cfg.redactor.redact_str(
                &format!("failed to fetch submodule {sub_path:?} ({safe_url}): {detail}"),
            )));
        }
    }

    let after_bytes = dir_apparent_bytes(&objects_dir);
    let delta = after_bytes.saturating_sub(before_bytes);
    state.fetched_bytes = state.fetched_bytes.saturating_add(delta);
    if state.fetched_bytes > state.cfg.max_submodule_bytes {
        return Err(SubmoduleFailure::Failed(format!(
            "submodule {sub_path:?} ({safe_url}) fetched {} bytes, exceeding max_submodule_bytes limit of {} bytes",
            state.fetched_bytes, state.cfg.max_submodule_bytes
        )));
    }

    let present = git::commits_present(state.cfg.host, mirror_root, &[oid.to_owned()]).map_err(
        |error| {
            SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
                "cannot verify fetched commit {oid} for submodule {sub_path:?} ({safe_url}): {error}"
            )))
        },
    )?;
    if !present.iter().any(|found| found == oid) {
        return Err(SubmoduleFailure::Failed(format!(
            "missing commit {oid} for submodule {sub_path:?} ({safe_url})"
        )));
    }

    let ref_name = format!("refs/barge-sub/{oid}");
    run_git(
        git_command(state.cfg.host)
            .arg("--git-dir")
            .arg(&mirror)
            .args(["update-ref", &ref_name, oid]),
        "git update-ref",
    )
    .map_err(|error| {
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot pin commit {oid} for submodule {sub_path:?} ({safe_url}): {error}"
        )))
    })?;

    Ok(())
}

enum FetchOutcome {
    Submodule(SubmoduleFailure),
    GitFailed(String),
}

#[allow(clippy::too_many_arguments)]
fn run_bounded_fetch(
    host: &HostEnv,
    mirror: &Path,
    git_env: &BTreeMap<String, String>,
    args: &[&str],
    objects_dir: &Path,
    before_bytes: u64,
    remaining_cap: u64,
    started: Instant,
    total_budget: Duration,
    cancelled: &Arc<AtomicBool>,
    sub_path: &str,
    safe_url: &str,
    redactor: &SecretRedactor,
) -> std::result::Result<(), FetchOutcome> {
    let mut cmd = git_command(host);
    for (key, value) in git_env {
        if key == "GIT_CONFIG_COUNT"
            || key.starts_with("GIT_CONFIG_KEY_")
            || key.starts_with("GIT_CONFIG_VALUE_")
        {
            cmd.env(key, value);
        }
    }
    cmd.arg("--git-dir")
        .arg(mirror)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and keeps
    // `git` and any transport/credential helper in a dedicated process group.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|error| {
        FetchOutcome::Submodule(SubmoduleFailure::Failed(format!(
            "cannot run git fetch for submodule {sub_path:?} ({safe_url}): {error}"
        )))
    })?;
    let pgid = child.id();
    let stderr_pipe = child.stderr.take();
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.by_ref().take(MAX_STDERR_BYTES).read_to_end(&mut buf);
            let _ = io::copy(&mut pipe, &mut io::sink());
        }
        buf
    });

    let status = loop {
        if cancelled.load(Ordering::SeqCst) {
            kill_group(pgid, &mut child);
            let _ = stderr_thread.join();
            cleanup_temp_objects(objects_dir);
            return Err(FetchOutcome::Submodule(SubmoduleFailure::Cancelled));
        }
        if started.elapsed() >= total_budget {
            kill_group(pgid, &mut child);
            let _ = stderr_thread.join();
            cleanup_temp_objects(objects_dir);
            return Err(FetchOutcome::Submodule(SubmoduleFailure::BudgetExpired));
        }
        let fetched = dir_apparent_bytes(objects_dir).saturating_sub(before_bytes);
        if fetched > remaining_cap {
            kill_group(pgid, &mut child);
            let _ = stderr_thread.join();
            cleanup_temp_objects(objects_dir);
            return Err(FetchOutcome::Submodule(SubmoduleFailure::Failed(format!(
                "submodule {sub_path:?} ({safe_url}) exceeded max_submodule_bytes limit"
            ))));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(error) => {
                kill_group(pgid, &mut child);
                let _ = stderr_thread.join();
                cleanup_temp_objects(objects_dir);
                return Err(FetchOutcome::Submodule(SubmoduleFailure::Failed(format!(
                    "cannot wait for git fetch of submodule {sub_path:?} ({safe_url}): {error}"
                ))));
            }
        }
    };

    let stderr = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        cleanup_temp_objects(objects_dir);
        let raw_detail = String::from_utf8_lossy(&stderr).trim().to_string();
        let detail = if raw_detail.is_empty() {
            format!("git fetch exited with status {status}")
        } else {
            redactor.redact_str(&raw_detail)
        };
        return Err(FetchOutcome::GitFailed(detail));
    }
    Ok(())
}

fn kill_group(pgid: u32, child: &mut Child) {
    if let Ok(pgid_i32) = i32::try_from(pgid) {
        // SAFETY: `pgid_i32` is our child's own process group created via `setpgid(0, 0)`.
        unsafe {
            libc::kill(-pgid_i32, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn cleanup_temp_objects(objects_dir: &Path) {
    let pack_dir = objects_dir.join("pack");
    if let Ok(entries) = fs::read_dir(&pack_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("tmp_") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(objects_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("incoming-") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn server_refuses_unadvertised(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("unadvertised object") || lower.contains("not allow request for unadvertised")
}

fn checkout_submodule(
    host: &HostEnv,
    parent_dir: &Path,
    rel_path: &str,
    sub_dir: &Path,
    mirror: &Path,
    safe_url: &str,
    oid: &str,
) -> Result<()> {
    ensure_no_symlinks(parent_dir, rel_path)?;
    match fs::symlink_metadata(sub_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Error::new(format!(
                    "submodule path {} is a symlink",
                    sub_dir.display()
                )));
            }
            if meta.is_dir() {
                fs::remove_dir_all(sub_dir).map_err(|error| {
                    Error::new(format!(
                        "cannot clear submodule directory {}: {error}",
                        sub_dir.display()
                    ))
                })?;
            } else {
                fs::remove_file(sub_dir).map_err(|error| {
                    Error::new(format!(
                        "cannot remove file at submodule path {}: {error}",
                        sub_dir.display()
                    ))
                })?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::new(format!(
                "cannot inspect submodule path {}: {error}",
                sub_dir.display()
            )));
        }
    }

    let format = git_stdout(
        git_command(host)
            .arg("--git-dir")
            .arg(mirror)
            .args(["rev-parse", "--show-object-format"]),
        "git rev-parse --show-object-format",
    )?;
    run_git(
        git_command(host)
            .args(["init", "--quiet", "--template="])
            .arg(format!("--object-format={format}"))
            .arg(sub_dir),
        "git init submodule",
    )?;
    let objects = fs::canonicalize(mirror.join("objects"))
        .map_err(|error| Error::new(format!("cannot resolve mirror object directory: {error}")))?;
    let mut alternate = objects.as_os_str().as_encoded_bytes().to_vec();
    if alternate.contains(&b'\n') {
        return Err(Error::new("mirror object directory contains a newline"));
    }
    alternate.push(b'\n');
    let sub_git = sub_dir.join(".git");
    fs::write(sub_git.join("objects/info/alternates"), alternate).map_err(|error| {
        Error::new(format!(
            "cannot set submodule object alternate {}: {error}",
            sub_git.display()
        ))
    })?;
    match fs::read(mirror.join("shallow")) {
        Ok(boundaries) => {
            fs::write(sub_git.join("shallow"), boundaries).map_err(|error| {
                Error::new(format!(
                    "cannot copy shallow boundaries for {}: {error}",
                    sub_dir.display()
                ))
            })?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Error::new(format!(
                "cannot read mirror shallow boundaries: {error}"
            )));
        }
    }
    run_git(
        git_command(host)
            .arg("-C")
            .arg(sub_dir)
            .args(["remote", "add", "origin", "--", safe_url]),
        "git remote add origin",
    )?;
    run_git(
        git_command(host)
            .arg("-C")
            .arg(sub_dir)
            .args(["checkout", "--force", "--detach", "--quiet", oid]),
        "git checkout submodule",
    )?;
    let head = git_stdout(
        git_command(host)
            .arg("-C")
            .arg(sub_dir)
            .args(["rev-parse", "HEAD"]),
        "git rev-parse HEAD",
    )?;
    if head != oid {
        return Err(Error::new(format!(
            "HEAD mismatch after submodule checkout: expected {oid}, got {head}"
        )));
    }
    Ok(())
}

fn read_gitlinks(host: &HostEnv, dir: &Path) -> Result<Vec<Gitlink>> {
    let output = run_git(
        git_command(host)
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "--stage", "-z"]),
        "git ls-files --stage",
    )?;
    let mut links = Vec::new();
    for entry in output.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let line = std::str::from_utf8(entry)
            .map_err(|_| Error::new("git ls-files returned a non-UTF-8 submodule path"))?;
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split_whitespace();
        let Some(mode) = parts.next() else {
            continue;
        };
        if mode != "160000" {
            continue;
        }
        let Some(oid) = parts.next() else {
            continue;
        };
        links.push(Gitlink {
            oid: oid.to_owned(),
            path: path.to_owned(),
        });
    }
    Ok(links)
}

fn read_gitmodules_urls(host: &HostEnv, dir: &Path) -> Result<BTreeMap<String, String>> {
    let path = dir.join(".gitmodules");
    let meta = fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::new(".gitmodules is missing for gitlinked submodules")
        } else {
            Error::new(format!("cannot inspect .gitmodules: {error}"))
        }
    })?;
    if !meta.is_file() {
        return Err(Error::new(".gitmodules must be a regular file"));
    }
    // Open once without following symlinks so `git config` reads the regular file.
    let _file = OpenOptions::new()
        .read(true)
        .open(&path)
        .map_err(|error| Error::new(format!("cannot open .gitmodules: {error}")))?;
    let output = run_git(
        git_command(host)
            .args(["config", "--file"])
            .arg(&path)
            .args(["--list", "-z"]),
        "git config --file .gitmodules",
    )?;
    parse_gitmodules_list_z(&output.stdout)
}

fn parse_gitmodules_list_z(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut paths: BTreeMap<String, String> = BTreeMap::new();
    let mut urls: BTreeMap<String, String> = BTreeMap::new();
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(entry)
            .map_err(|_| Error::new(".gitmodules contains non-UTF-8 text"))?;
        let Some((key, value)) = text.split_once('\n') else {
            continue;
        };
        let Some(rest) = key.strip_prefix("submodule.") else {
            continue;
        };
        let Some((name, field)) = rest.rsplit_once('.') else {
            continue;
        };
        match field {
            "path" => {
                paths.insert(name.to_owned(), value.to_owned());
            }
            "url" => {
                urls.insert(name.to_owned(), value.to_owned());
            }
            _ => {}
        }
    }
    let mut by_path = BTreeMap::new();
    for (name, path) in paths {
        if let Some(url) = urls.get(&name) {
            if by_path.insert(path.clone(), url.clone()).is_some() {
                return Err(Error::new(format!(
                    ".gitmodules declares submodule path {path:?} more than once"
                )));
            }
        }
    }
    Ok(by_path)
}

fn validate_rel_submodule_path(path: &str) -> Result<()> {
    if path.is_empty() || path.contains('\0') {
        return Err(Error::new("path must not be empty"));
    }
    let rel = Path::new(path);
    let mut count = 0;
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                count += 1;
                if seg.to_string_lossy().eq_ignore_ascii_case(".git") {
                    return Err(Error::new("path cannot enter .git"));
                }
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(Error::new("path must be a normalised relative path"));
            }
        }
    }
    if count == 0 {
        return Err(Error::new("path must not be empty"));
    }
    Ok(())
}

fn ensure_no_symlinks(base: &Path, rel_path: &str) -> Result<()> {
    let mut current = base.to_path_buf();
    for component in Path::new(rel_path).components() {
        let Component::Normal(seg) = component else {
            return Err(Error::new("invalid submodule path component"));
        };
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::new(format!(
                    "submodule path component {} is a symlink",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::new(format!(
                    "cannot inspect {}: {error}",
                    current.display()
                )));
            }
        }
    }
    Ok(())
}

fn validate_git_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|ch| ch == '\0' || ch == '\r' || ch == '\n')
    {
        return Err(Error::new("submodule URL is invalid"));
    }
    Ok(())
}

fn is_relative_url(url: &str) -> bool {
    url == "." || url == ".." || url.starts_with("./") || url.starts_with("../")
}

/// Resolve a relative submodule URL (`./...` or `../...`) against `parent_url`
/// when `parent_url` is a network URL; otherwise refuse.
pub(crate) fn resolve_submodule_url(parent_url: &str, raw_url: &str) -> Result<String> {
    let raw = raw_url.trim();
    if !is_relative_url(raw) {
        return Ok(raw.to_owned());
    }
    let parent = parse_network_base(parent_url).ok_or_else(|| {
        Error::new(format!(
            "relative URL cannot resolve because parent source {:?} is not a network URL",
            redact_url_credentials(parent_url)
        ))
    })?;
    let mut segments = parent.segments;
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(Error::new(
                        "relative URL climbs above the parent repository root",
                    ));
                }
            }
            other => segments.push(other.to_owned()),
        }
    }
    if segments.is_empty() {
        return Err(Error::new("resolved submodule URL has no repository path"));
    }
    Ok(match parent.kind {
        NetworkBaseKind::Scheme { scheme, authority } => {
            format!("{scheme}://{authority}/{}", segments.join("/"))
        }
        NetworkBaseKind::Scp { user_host } => {
            format!("{user_host}:{}", segments.join("/"))
        }
    })
}

enum NetworkBaseKind {
    Scheme { scheme: String, authority: String },
    Scp { user_host: String },
}

struct NetworkBase {
    kind: NetworkBaseKind,
    segments: Vec<String>,
}

fn parse_network_base(url: &str) -> Option<NetworkBase> {
    let trimmed = url.trim().trim_end_matches('/');
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        if !matches!(scheme_lower.as_str(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = match rest.split_once('/') {
            Some((auth, path)) => (auth, path),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.chars().any(char::is_whitespace) {
            return None;
        }
        let segments = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        return Some(NetworkBase {
            kind: NetworkBaseKind::Scheme {
                scheme: scheme_lower,
                authority: authority.to_owned(),
            },
            segments,
        });
    }
    if let Some((user_host, path)) = trimmed.split_once(':') {
        if !user_host.is_empty()
            && user_host.len() > 1
            && !user_host.contains('/')
            && !user_host.contains('\\')
            && !user_host.chars().any(char::is_whitespace)
            && !path.is_empty()
        {
            let segments = path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            return Some(NetworkBase {
                kind: NetworkBaseKind::Scp {
                    user_host: user_host.to_owned(),
                },
                segments,
            });
        }
    }
    None
}

/// Remove any embedded userinfo password (or HTTP/HTTPS userinfo) before
/// displaying a repository URL in error messages or logs.
pub(crate) fn redact_url_credentials(url: &str) -> String {
    let trimmed = url.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let (authority, tail) = match rest.split_once('/') {
            Some((auth, path)) => (auth, Some(path)),
            None => (rest, None),
        };
        if let Some((userinfo, host)) = authority.rsplit_once('@') {
            let scheme_lower = scheme.to_ascii_lowercase();
            let cleaned_auth = if matches!(scheme_lower.as_str(), "http" | "https") {
                host.to_owned()
            } else if let Some((user, _)) = userinfo.split_once(':') {
                format!("{user}@{host}")
            } else {
                authority.to_owned()
            };
            return match tail {
                Some(path) => format!("{scheme}://{cleaned_auth}/{path}"),
                None => format!("{scheme}://{cleaned_auth}"),
            };
        }
    }
    trimmed.to_owned()
}

/// Normalise a submodule URL for keying its bare mirror cache.
pub(crate) fn normalize_mirror_url(url: &str, rewrite_hosts: &[String]) -> String {
    let mut work = url.trim().to_owned();
    if let Some((user_host, path)) = split_scp(&work) {
        let host = user_host
            .rsplit_once('@')
            .map_or(user_host, |(_, h)| h)
            .to_ascii_lowercase();
        if rewrite_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host))
            && user_host.starts_with("git@")
        {
            work = format!("https://{host}/{}", path.trim_start_matches('/'));
        } else {
            let user = user_host
                .rsplit_once('@')
                .map(|(u, _)| format!("{u}@"))
                .unwrap_or_default();
            work = format!("ssh://{user}{host}/{}", path.trim_start_matches('/'));
        }
    }

    if let Some((scheme, rest)) = work.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        let (authority, path) = match rest.split_once('/') {
            Some((auth, path)) => (auth, path),
            None => (rest, ""),
        };
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, authority),
        };
        let host_lower = host_port.to_ascii_lowercase();
        let clean_path = strip_git_suffix(path);
        if scheme_lower == "ssh"
            && userinfo.is_some_and(|u| u == "git")
            && rewrite_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&host_lower))
        {
            return if clean_path.is_empty() {
                format!("https://{host_lower}")
            } else {
                format!("https://{host_lower}/{clean_path}")
            };
        }
        let cleaned_auth = if matches!(scheme_lower.as_str(), "http" | "https") {
            host_lower
        } else if let Some(user) = userinfo {
            let user_only = user.split_once(':').map_or(user, |(u, _)| u);
            format!("{user_only}@{host_lower}")
        } else {
            host_lower
        };
        return if clean_path.is_empty() {
            format!("{scheme_lower}://{cleaned_auth}")
        } else {
            format!("{scheme_lower}://{cleaned_auth}/{clean_path}")
        };
    }

    strip_git_suffix(&work).to_owned()
}

fn split_scp(url: &str) -> Option<(&str, &str)> {
    if url.contains("://") {
        return None;
    }
    let (user_host, path) = url.split_once(':')?;
    if user_host.len() > 1 && !user_host.contains('/') && !user_host.contains('\\') {
        Some((user_host, path))
    } else {
        None
    }
}

fn strip_git_suffix(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
}

fn dir_apparent_bytes(root: &Path) -> u64 {
    let mut stack = vec![root.to_path_buf()];
    let mut total = 0u64;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_urls_resolve_against_network_sources_and_refuse_local() {
        assert_eq!(
            resolve_submodule_url("https://github.com/org/super.git", "../sub.git").unwrap(),
            "https://github.com/org/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("https://github.com/org/super.git/", "../sub.git").unwrap(),
            "https://github.com/org/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("ssh://git@example.test:2222/team/super.git", "../sub.git")
                .unwrap(),
            "ssh://git@example.test:2222/team/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("git@github.com:org/super.git", "../sub.git").unwrap(),
            "git@github.com:org/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("https://github.com/org/super.git", "./nested/sub.git").unwrap(),
            "https://github.com/org/super.git/nested/sub.git"
        );
        assert!(resolve_submodule_url("/Users/tom/src/super", "../sub.git").is_err());
        assert!(resolve_submodule_url("file:///tmp/super.git", "../sub.git").is_err());
        assert!(
            resolve_submodule_url("https://github.com/org/super.git", "../../../x.git").is_err()
        );
    }

    #[test]
    fn mirror_url_normalisation_and_credential_redaction() {
        let hosts = vec!["github.com".to_string()];
        let a = normalize_mirror_url("https://GitHub.COM/Org/Repo.git/", &hosts);
        let b = normalize_mirror_url("ssh://git@github.com/Org/Repo", &hosts);
        let c = normalize_mirror_url("git@github.com:Org/Repo.git", &hosts);
        let d = normalize_mirror_url("https://user:secret@github.com/Org/Repo.git", &hosts);
        assert_eq!(a, "https://github.com/Org/Repo");
        assert_eq!(b, a);
        assert_eq!(c, a);
        assert_eq!(d, a);

        assert_eq!(
            redact_url_credentials("https://x-access-token:ghp_secret@github.com/org/repo.git"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(
            redact_url_credentials("ssh://git:pass@example.test/org/repo.git"),
            "ssh://git@example.test/org/repo.git"
        );
    }

    #[test]
    fn parse_gitmodules_extracts_paths_and_urls() {
        let data = b"submodule.ext/a.path\nexternal/a\x00submodule.ext/a.url\n../a.git\x00submodule.ext/b.path\nexternal/b\x00submodule.ext/b.url\nhttps://example.test/b.git\x00";
        let map = parse_gitmodules_list_z(data).unwrap();
        assert_eq!(map.get("external/a").unwrap(), "../a.git");
        assert_eq!(map.get("external/b").unwrap(), "https://example.test/b.git");
    }
}
