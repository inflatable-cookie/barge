//! Git bare-mirror management, bundle ingestion, patch application, submodule
//! and LFS refusal, and exact tree verification.
//!
//! Every `git` invocation passes an explicit argv with no shell, clears the
//! inherited environment (`env_clear`), and supplies only `HOME`, `PATH`,
//! `USER` and `GIT_TERMINAL_PROMPT=0`.

pub(super) mod seed;

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use barge_machine::auth;
use sha2::{Digest, Sha256};

use crate::runs::archive::ArchiveBody;
use crate::runs::exec::HostEnv;
use crate::{Error, Result};

const LFS_POINTER_HEADER: &[u8] = b"version https://git-lfs.github.com/spec/v1";
/// Maximum size of a file we inspect for a Git LFS pointer header.
const MAX_LFS_POINTER_BYTES: u64 = 1024;

/// Stable 16-hex-char identifier for a repo string.
pub(crate) fn repo_hash(repo: &str) -> String {
    let digest = Sha256::digest(repo.as_bytes());
    auth::hex(&digest[..8])
}

/// Validate a git commit SHA (7..=64 ASCII hex chars, rejecting flag-like input).
pub(crate) fn validate_commit_sha(value: &str) -> Result<()> {
    if value.len() < 7 || value.len() > 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::new(format!(
            "invalid commit SHA {value:?}: expected 7 to 64 hex characters"
        )));
    }
    Ok(())
}

/// Path to the bare mirror inside a repo's mirror root.
pub(crate) fn mirror_dir(mirror_root: &Path) -> PathBuf {
    mirror_root.join("mirror.git")
}

/// Query which of `commits` exist as commit objects in the bare mirror.
pub(crate) fn commits_present(
    host: &HostEnv,
    mirror_root: &Path,
    commits: &[String],
) -> Result<Vec<String>> {
    let mirror = mirror_dir(mirror_root);
    if !mirror.exists() {
        return Ok(Vec::new());
    }
    let mut have = Vec::new();
    for commit in commits {
        validate_commit_sha(commit)?;
        let status = git_command(host)
            .arg("--git-dir")
            .arg(&mirror)
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .status()
            .map_err(|error| Error::new(format!("cannot run git cat-file: {error}")))?;
        if status.success() {
            have.push(commit.clone());
        }
    }
    Ok(have)
}

/// Apply a git bundle into the repo's bare mirror, creating the mirror if
/// needed, and pin every unbundled head ref so `git gc` never drops it.
pub(crate) fn apply_bundle(
    host: &HostEnv,
    mirror_root: &Path,
    request_id: &str,
    bundle_bytes: &[u8],
) -> Result<()> {
    let mirror = ensure_bare_mirror(host, mirror_root)?;
    let bundle_path = mirror_root.join(format!(".upload-{request_id}.bundle"));
    fs::write(&bundle_path, bundle_bytes).map_err(|error| {
        Error::new(format!(
            "cannot write temporary bundle {}: {error}",
            bundle_path.display()
        ))
    })?;
    let outcome = unbundle_and_pin(host, &mirror, &bundle_path);
    let _ = fs::remove_file(&bundle_path);
    outcome
}

pub(super) fn ensure_bare_mirror(host: &HostEnv, mirror_root: &Path) -> Result<PathBuf> {
    ensure_bare_mirror_with_format(host, mirror_root, None)
}

pub(super) fn ensure_bare_mirror_with_format(
    host: &HostEnv,
    mirror_root: &Path,
    object_format: Option<&str>,
) -> Result<PathBuf> {
    let mirror = mirror_dir(mirror_root);
    if mirror.join("HEAD").exists() {
        return Ok(mirror);
    }
    fs::create_dir_all(&mirror).map_err(|error| {
        Error::new(format!(
            "cannot create mirror directory {}: {error}",
            mirror.display()
        ))
    })?;
    let mut cmd = git_command(host);
    cmd.arg("init").arg("--bare").arg("--quiet");
    if let Some(format) = object_format {
        cmd.arg(format!("--object-format={format}"));
    }
    cmd.arg(&mirror);
    run_git(&mut cmd, "git init --bare")?;
    Ok(mirror)
}

pub(crate) fn apply_streamed_bundle(host: &HostEnv, mirror_root: &Path, file: File) -> Result<()> {
    let mirror = ensure_bare_mirror(host, mirror_root)?;
    let output = run_git(
        git_command(host)
            .arg("--git-dir")
            .arg(&mirror)
            .args(["bundle", "unbundle", "-"])
            .stdin(file),
        "git bundle unbundle",
    )?;
    pin_bundle_heads(host, &mirror, &output)
}

fn unbundle_and_pin(host: &HostEnv, mirror: &Path, bundle_path: &Path) -> Result<()> {
    let output = run_git(
        git_command(host)
            .arg("--git-dir")
            .arg(mirror)
            .arg("bundle")
            .arg("unbundle")
            .arg(bundle_path),
        "git bundle unbundle",
    )?;
    pin_bundle_heads(host, mirror, &output)
}

fn pin_bundle_heads(host: &HostEnv, mirror: &Path, output: &Output) -> Result<()> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let Some(sha) = line.split_whitespace().next() else {
            continue;
        };
        if validate_commit_sha(sha).is_ok() {
            let ref_name = format!("refs/barge-uploads/{sha}");
            run_git(
                git_command(host)
                    .arg("--git-dir")
                    .arg(mirror)
                    .args(["update-ref", &ref_name, sha]),
                "git update-ref",
            )?;
        }
    }
    Ok(())
}

/// Prepare the slot's checkout at `base`, apply `patch` if present, reject
/// submodules and Git LFS, and verify `HEAD` plus `git write-tree` matches
/// `expected_tree`. Returns the verified tree SHA.
pub(crate) fn sync_checkout(
    host: &HostEnv,
    mirror_root: &Path,
    checkout_dir: &Path,
    base: &str,
    patch: Option<&[u8]>,
    expected_tree: &str,
    allow_submodules: bool,
) -> Result<String> {
    validate_commit_sha(base)?;
    let mirror = mirror_dir(mirror_root);
    if !mirror.join("HEAD").exists() {
        return Err(Error::new(
            "bare mirror does not exist; upload source before starting a run",
        ));
    }

    prepare_slot_repo(host, &mirror, checkout_dir, base, allow_submodules)?;

    if let Some(patch_bytes) = patch {
        if !patch_bytes.is_empty() {
            apply_patch(
                host,
                checkout_dir,
                &checkout_dir.join(".git").join("barge-run.patch"),
                patch_bytes,
                true,
                None,
            )?;
        }
    }

    if !allow_submodules {
        reject_submodules(host, checkout_dir, Some(checkout_dir))?;
    }
    reject_lfs(host, checkout_dir, None)?;

    let head = git_stdout(
        git_command(host)
            .arg("-C")
            .arg(checkout_dir)
            .args(["rev-parse", "HEAD"]),
        "git rev-parse HEAD",
    )?;
    let resolved_base = git_stdout(
        git_command(host).arg("-C").arg(checkout_dir).args([
            "rev-parse",
            "--verify",
            &format!("{base}^{{commit}}"),
        ]),
        "git rev-parse base",
    )?;
    if head != resolved_base {
        return Err(Error::new(format!(
            "HEAD mismatch after checkout: expected {resolved_base}, got {head}"
        )));
    }

    let actual_tree = git_stdout(
        git_command(host)
            .arg("-C")
            .arg(checkout_dir)
            .arg("write-tree"),
        "git write-tree",
    )?;
    verify_tree_matches(&head, &actual_tree, expected_tree, false)
}

/// Prepare the slot's work tree from an uploaded tree archive (without `.git`),
/// apply `patch` if present, reject submodules and Git LFS, and verify the
/// resulting tree matches `expected_tree`. Returns the verified tree SHA.
pub(crate) fn sync_archive_checkout(
    host: &HostEnv,
    request_id: &str,
    checkout_dir: &Path,
    base: &str,
    archive: &ArchiveBody,
    patch: Option<&[u8]>,
    expected_tree: &str,
) -> Result<String> {
    validate_commit_sha(base)?;
    if checkout_dir.exists() || fs::symlink_metadata(checkout_dir).is_ok() {
        remove_checkout_path(checkout_dir)?;
    }
    fs::create_dir_all(checkout_dir).map_err(|error| {
        Error::new(format!(
            "cannot create checkout directory {}: {error}",
            checkout_dir.display()
        ))
    })?;

    archive.unpack(checkout_dir)?;

    let scratch = TempSyncDir::create(
        &checkout_dir.with_file_name(format!(".barge-archive-verify-{request_id}")),
    )?;

    if let Some(patch_bytes) = patch {
        if !patch_bytes.is_empty() {
            let canonical_checkout = fs::canonicalize(checkout_dir).map_err(|error| {
                Error::new(format!(
                    "cannot resolve checkout directory {}: {error}",
                    checkout_dir.display()
                ))
            })?;
            let ceiling = canonical_checkout.parent().map(Path::to_path_buf);
            apply_patch(
                host,
                checkout_dir,
                &scratch.path.join("barge-run.patch"),
                patch_bytes,
                false,
                ceiling.as_deref(),
            )?;
        }
    }

    let verify_git = scratch.path.join("verify.git");
    let object_format = expected_object_format(expected_tree);
    run_git(
        git_command(host)
            .arg("init")
            .arg("--bare")
            .arg("--quiet")
            .arg(format!("--object-format={object_format}"))
            .arg(&verify_git),
        "git init --bare",
    )?;
    run_git(
        git_command(host)
            .arg("--git-dir")
            .arg(&verify_git)
            .arg("--work-tree")
            .arg(checkout_dir)
            .args(["add", "-A", "-f"]),
        "git add",
    )?;

    reject_submodules(host, checkout_dir, None)?;
    reject_lfs(host, checkout_dir, Some(&verify_git))?;

    let actual_tree = git_stdout(
        git_command(host)
            .arg("--git-dir")
            .arg(&verify_git)
            .arg("write-tree"),
        "git write-tree",
    )?;
    verify_tree_matches(base, &actual_tree, expected_tree, true)
}

struct TempSyncDir {
    path: PathBuf,
}

impl TempSyncDir {
    fn create(path: &Path) -> Result<Self> {
        if path.exists() {
            fs::remove_dir_all(path).map_err(|error| {
                Error::new(format!(
                    "cannot clear temporary sync directory {}: {error}",
                    path.display()
                ))
            })?;
        }
        fs::create_dir_all(path).map_err(|error| {
            Error::new(format!(
                "cannot create temporary sync directory {}: {error}",
                path.display()
            ))
        })?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

impl Drop for TempSyncDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn remove_checkout_path(checkout_dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(checkout_dir).map_err(|error| {
        Error::new(format!(
            "cannot inspect checkout {}: {error}",
            checkout_dir.display()
        ))
    })?;
    if meta.is_dir() {
        fs::remove_dir_all(checkout_dir)
    } else {
        fs::remove_file(checkout_dir)
    }
    .map_err(|error| {
        Error::new(format!(
            "cannot clean checkout {}: {error}",
            checkout_dir.display()
        ))
    })
}

fn expected_object_format(expected_tree: &str) -> &'static str {
    let tree_part = expected_tree
        .split_once('+')
        .map_or(expected_tree, |(_, tree)| tree);
    if tree_part.len() == 64 {
        "sha256"
    } else {
        "sha1"
    }
}

fn verify_tree_matches(
    head: &str,
    actual_tree: &str,
    expected_tree: &str,
    is_archive: bool,
) -> Result<String> {
    let combined = format!("{head}+{actual_tree}");
    if expected_tree != actual_tree && expected_tree != combined {
        return Err(Error::new(if is_archive {
            format!(
                "tree mismatch in archive checkout (repositories using export-ignore or export-subst in .gitattributes change git archive output): expected {expected_tree}, got {combined}"
            )
        } else {
            format!("tree mismatch: expected {expected_tree}, got {combined}")
        }));
    }
    Ok(actual_tree.to_string())
}

const SUBMODULE_MARKER_NAME: &str = "barge-submodules";

fn prepare_slot_repo(
    host: &HostEnv,
    mirror: &Path,
    checkout_dir: &Path,
    base: &str,
    allow_submodules: bool,
) -> Result<()> {
    let shallow = match fs::read(mirror.join("shallow")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(Error::new(format!(
                "cannot read mirror shallow file: {error}"
            )))
        }
    };
    let slot_git = checkout_dir.join(".git");
    let ready = fs::symlink_metadata(checkout_dir).is_ok_and(|meta| meta.is_dir())
        && fs::symlink_metadata(&slot_git).is_ok_and(|meta| meta.is_dir());
    let needs_clone = if ready {
        sync_slot_boundaries(&slot_git, shallow.as_deref())?;
        let clean_submodules = allow_submodules || slot_git.join(SUBMODULE_MARKER_NAME).exists();
        let has_base = git_command(host)
            .arg("-C")
            .arg(checkout_dir)
            .args(["cat-file", "-e", &format!("{base}^{{commit}}")])
            .status()
            .is_ok_and(|s| s.success());
        if !has_base {
            let _ = git_command(host)
                .arg("-C")
                .arg(checkout_dir)
                .args(["fetch", "--no-tags", "--update-shallow"])
                .arg(mirror)
                .arg(base)
                .status();
        }
        reset_and_checkout(host, checkout_dir, base, clean_submodules).is_err()
    } else {
        true
    };

    if needs_clone {
        if fs::symlink_metadata(checkout_dir).is_ok() {
            remove_checkout_path(checkout_dir)?;
        }
        if let Some(shallow) = shallow.as_deref() {
            create_shallow_slot(host, mirror, checkout_dir, shallow)?;
        } else {
            run_git(
                git_command(host)
                    .args(["clone", "--shared", "--no-checkout", "--quiet"])
                    .arg(mirror)
                    .arg(checkout_dir),
                "git clone --shared",
            )?;
        }
        run_git(
            git_command(host)
                .arg("-C")
                .arg(checkout_dir)
                .args(["checkout", "--force", "--detach", "--quiet", base]),
            "git checkout",
        )?;
    }
    sync_submodule_marker(&slot_git, allow_submodules)?;
    Ok(())
}

fn sync_submodule_marker(slot_git: &Path, allow_submodules: bool) -> Result<()> {
    let marker = slot_git.join(SUBMODULE_MARKER_NAME);
    if allow_submodules {
        fs::write(&marker, b"checkout\n").map_err(|error| {
            Error::new(format!(
                "cannot record submodule marker {}: {error}",
                marker.display()
            ))
        })?;
    } else if let Err(error) = fs::remove_file(&marker) {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(Error::new(format!(
                "cannot clear submodule marker {}: {error}",
                marker.display()
            )));
        }
    }
    Ok(())
}

fn create_shallow_slot(
    host: &HostEnv,
    mirror: &Path,
    checkout: &Path,
    boundaries: &[u8],
) -> Result<()> {
    // Git's local clone path does not install shared alternates for a shallow
    // source. Initialize the same layout explicitly and copy its boundaries.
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
            .arg(checkout),
        "git init shallow checkout",
    )?;
    let objects = fs::canonicalize(mirror.join("objects"))
        .map_err(|error| Error::new(format!("cannot resolve mirror object directory: {error}")))?;
    let mut alternate = objects.as_os_str().as_encoded_bytes().to_vec();
    if alternate.contains(&b'\n') {
        return Err(Error::new("mirror object directory contains a newline"));
    }
    alternate.push(b'\n');
    let slot_git = checkout.join(".git");
    fs::write(slot_git.join("objects/info/alternates"), alternate)
        .map_err(|error| Error::new(format!("cannot set shallow checkout alternate: {error}")))?;
    sync_slot_boundaries(&slot_git, Some(boundaries))?;
    run_git(
        git_command(host)
            .arg("-C")
            .arg(checkout)
            .args(["remote", "add", "origin"])
            .arg(mirror),
        "git remote add origin",
    )?;
    Ok(())
}

fn sync_slot_boundaries(slot_git: &Path, boundaries: Option<&[u8]>) -> Result<()> {
    let path = slot_git.join("shallow");
    let write = || -> io::Result<()> {
        if let Some(boundaries) = boundaries {
            let mut file = tempfile::NamedTempFile::new_in(slot_git)?;
            file.write_all(boundaries)?;
            file.persist(path)?;
        } else if let Err(error) = fs::remove_file(path) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        Ok(())
    };
    write().map_err(|error| Error::new(format!("cannot update checkout shallow file: {error}")))
}

fn reset_and_checkout(
    host: &HostEnv,
    checkout_dir: &Path,
    base: &str,
    clean_submodules: bool,
) -> Result<()> {
    let _ = git_command(host)
        .arg("-C")
        .arg(checkout_dir)
        .args(["reset", "--hard", "--quiet"])
        .status();
    let clean_flag = if clean_submodules { "-ffdx" } else { "-fdx" };
    run_git(
        git_command(host)
            .arg("-C")
            .arg(checkout_dir)
            .args(["clean", clean_flag, "--quiet"]),
        "git clean",
    )?;
    run_git(
        git_command(host)
            .arg("-C")
            .arg(checkout_dir)
            .args(["checkout", "--force", "--detach", "--quiet", base]),
        "git checkout",
    )?;
    if clean_submodules {
        // Clean again after switching commits so any tracked submodule directory
        // removed in `base` (which contains its own `.git`) is removed too.
        run_git(
            git_command(host)
                .arg("-C")
                .arg(checkout_dir)
                .args(["clean", "-ffdx", "--quiet"]),
            "git clean",
        )?;
    }
    Ok(())
}

fn apply_patch(
    host: &HostEnv,
    checkout_dir: &Path,
    patch_path: &Path,
    patch_bytes: &[u8],
    update_index: bool,
    ceiling: Option<&Path>,
) -> Result<()> {
    fs::write(patch_path, patch_bytes).map_err(|error| {
        Error::new(format!(
            "cannot write patch file {}: {error}",
            patch_path.display()
        ))
    })?;
    let mut cmd = git_command(host);
    if let Some(dir) = ceiling {
        cmd.env("GIT_CEILING_DIRECTORIES", dir);
    }
    cmd.arg("-C").arg(checkout_dir).arg("apply");
    if update_index {
        cmd.arg("--index");
    }
    cmd.arg(patch_path);
    let label = if update_index {
        "git apply --index"
    } else {
        "git apply"
    };
    let outcome = run_git(&mut cmd, label);
    let _ = fs::remove_file(patch_path);
    outcome.map(|_| ())
}

fn reject_submodules(host: &HostEnv, checkout_dir: &Path, repo_dir: Option<&Path>) -> Result<()> {
    if checkout_dir.join(".gitmodules").exists() {
        return Err(Error::new(
            "submodules (.gitmodules) are not supported for remote runs",
        ));
    }
    if let Some(dir) = repo_dir {
        let output = run_git(
            git_command(host)
                .arg("-C")
                .arg(dir)
                .args(["ls-files", "--stage"]),
            "git ls-files --stage",
        )?;
        let listing = String::from_utf8_lossy(&output.stdout);
        if listing.lines().any(|line| line.starts_with("160000 ")) {
            return Err(Error::new(
                "gitlink submodule entries are not supported for remote runs",
            ));
        }
    }
    Ok(())
}

fn reject_lfs(host: &HostEnv, checkout_dir: &Path, git_dir: Option<&Path>) -> Result<()> {
    let gitattributes = checkout_dir.join(".gitattributes");
    if let Ok(contents) = fs::read_to_string(&gitattributes) {
        if contents.contains("filter=lfs") {
            return Err(Error::new(
                "Git LFS (.gitattributes filter=lfs) is not supported for remote runs",
            ));
        }
    }
    let mut cmd = git_command(host);
    match git_dir {
        Some(dir) => {
            cmd.arg("--git-dir").arg(dir);
        }
        None => {
            cmd.arg("-C").arg(checkout_dir);
        }
    }
    let output = run_git(cmd.args(["ls-files", "-z"]), "git ls-files")?;
    for rel_bytes in output.stdout.split(|&b| b == 0) {
        if rel_bytes.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(rel_bytes) else {
            continue;
        };
        let path = checkout_dir.join(rel);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_LFS_POINTER_BYTES {
            continue;
        }
        if let Ok(bytes) = fs::read(&path) {
            if bytes.starts_with(LFS_POINTER_HEADER) {
                return Err(Error::new(format!(
                    "Git LFS pointer detected at {rel}; Git LFS is not supported for remote runs"
                )));
            }
        }
    }
    Ok(())
}

/// Construct a `git` command with a cleared environment carrying only `HOME`,
/// `PATH`, `USER` and `GIT_TERMINAL_PROMPT=0` (Tom's environment limit).
pub(super) fn git_command(host: &HostEnv) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("HOME", &host.home)
        .env("PATH", &host.path)
        .env("USER", &host.user)
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

pub(super) fn run_git(cmd: &mut Command, label: &str) -> Result<Output> {
    let output = cmd
        .output()
        .map_err(|error| Error::new(format!("cannot run {label}: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(Error::new(if detail.is_empty() {
            format!("{label} failed with status {}", output.status)
        } else {
            format!("{label} failed: {detail}")
        }));
    }
    Ok(output)
}

pub(super) fn git_stdout(cmd: &mut Command, label: &str) -> Result<String> {
    let output = run_git(cmd, label)?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn git_command_clears_environment_and_sets_only_allowed_vars() {
        let host = HostEnv {
            home: PathBuf::from("/home/unprivileged"),
            path: "/usr/bin:/bin".to_string(),
            user: "unprivileged".to_string(),
            transient_units: false,
        };
        let cmd = git_command(&host);
        let envs: BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.len(), 4, "{envs:?}");
        assert_eq!(
            envs.get("HOME").and_then(|v| v.as_deref()),
            Some("/home/unprivileged")
        );
        assert_eq!(
            envs.get("PATH").and_then(|v| v.as_deref()),
            Some("/usr/bin:/bin")
        );
        assert_eq!(
            envs.get("USER").and_then(|v| v.as_deref()),
            Some("unprivileged")
        );
        assert_eq!(
            envs.get("GIT_TERMINAL_PROMPT").and_then(|v| v.as_deref()),
            Some("0")
        );
    }
}
