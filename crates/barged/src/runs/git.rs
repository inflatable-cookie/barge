//! Git bare-mirror management, bundle ingestion, patch application, submodule
//! and LFS refusal, and exact tree verification.
//!
//! Host Git runs with an explicit argv and a cleared environment. Checkout
//! operations use fresh local metadata and disable ambient Git configuration.

pub(super) mod seed;

use std::fs::{self, File};
use std::io::{self, Seek, Write};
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
        let status = isolated_git_command(host)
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
        sanitize_mirror_config(&mirror)?;
        return Ok(mirror);
    }
    fs::create_dir_all(&mirror).map_err(|error| {
        Error::new(format!(
            "cannot create mirror directory {}: {error}",
            mirror.display()
        ))
    })?;
    let mut cmd = isolated_git_command(host);
    cmd.args(["init", "--bare", "--quiet", "--template="]);
    if let Some(format) = object_format {
        cmd.arg(format!("--object-format={format}"));
    }
    cmd.arg(&mirror);
    run_git(&mut cmd, "git init --bare")?;
    Ok(mirror)
}

/// Replace an existing bare mirror's `config` with the minimal daemon-owned
/// bare configuration, preserving only `extensions.objectformat = sha256`.
/// Existing mirrors may have been altered before native-unit isolation made
/// `barged/mirrors` read-only, so host Git never trusts repository config.
pub(super) fn sanitize_mirror_config(mirror: &Path) -> Result<()> {
    let config_path = mirror.join("config");
    let sha256 = match fs::symlink_metadata(&config_path) {
        Ok(meta) if meta.file_type().is_file() => fs::read(&config_path)
            .ok()
            .is_some_and(|bytes| config_uses_sha256(&String::from_utf8_lossy(&bytes))),
        _ => false,
    };
    let clean = if sha256 {
        "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = true\n[extensions]\n\tobjectformat = sha256\n"
    } else {
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n"
    };
    let mut temp = tempfile::NamedTempFile::new_in(mirror).map_err(|error| {
        Error::new(format!(
            "cannot create clean mirror config in {}: {error}",
            mirror.display()
        ))
    })?;
    temp.write_all(clean.as_bytes()).map_err(|error| {
        Error::new(format!(
            "cannot write clean mirror config in {}: {error}",
            mirror.display()
        ))
    })?;
    temp.persist(&config_path).map_err(|error| {
        Error::new(format!(
            "cannot install clean mirror config {}: {}",
            config_path.display(),
            error.error
        ))
    })?;
    Ok(())
}

fn config_uses_sha256(contents: &str) -> bool {
    let mut in_extensions = false;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_extensions = line[1..line.len() - 1]
                .trim()
                .eq_ignore_ascii_case("extensions");
            continue;
        }
        if !in_extensions {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("objectformat") {
            continue;
        }
        let value = value
            .split(['#', ';'])
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"');
        if value.eq_ignore_ascii_case("sha256") {
            return true;
        }
    }
    false
}

pub(crate) fn apply_streamed_bundle(host: &HostEnv, mirror_root: &Path, file: File) -> Result<()> {
    let mirror = ensure_bare_mirror(host, mirror_root)?;
    let output = run_git(
        isolated_git_command(host)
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
        isolated_git_command(host)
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
                isolated_git_command(host)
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

    prepare_slot_repo(host, &mirror, checkout_dir, base)?;

    let git = || slot_git_command(host, checkout_dir);
    if let Some(patch_bytes) = patch.filter(|bytes| !bytes.is_empty()) {
        apply_patch(&mut git(), patch_bytes, &checkout_dir.join(".git"), true)?;
    }

    if !allow_submodules {
        reject_submodules(checkout_dir, Some(&mut git()))?;
    }
    reject_lfs(checkout_dir, &mut git())?;

    let head = git_stdout(git().args(["rev-parse", "HEAD"]), "git rev-parse HEAD")?;
    let resolved_base = git_stdout(
        git().args(["rev-parse", "--verify", &format!("{base}^{{commit}}")]),
        "git rev-parse base",
    )?;
    if head != resolved_base {
        return Err(Error::new(format!(
            "HEAD mismatch after checkout: expected {resolved_base}, got {head}"
        )));
    }

    let actual_tree = git_stdout(git().arg("write-tree"), "git write-tree")?;
    verify_tree_matches(&head, &actual_tree, expected_tree, false)
}

/// Prepare the slot's work tree from an uploaded tree archive (without `.git`),
/// apply `patch` if present, reject submodules and Git LFS, and verify the
/// resulting tree matches `expected_tree`. Returns the verified tree SHA.
pub(crate) fn sync_archive_checkout(
    host: &HostEnv,
    checkout_dir: &Path,
    base: &str,
    archive: &ArchiveBody,
    patch: Option<&[u8]>,
    expected_tree: &str,
) -> Result<String> {
    validate_commit_sha(base)?;
    remove_checkout_path(checkout_dir)?;
    fs::create_dir(checkout_dir).map_err(|error| {
        Error::new(format!(
            "cannot create checkout directory {}: {error}",
            checkout_dir.display()
        ))
    })?;

    archive.unpack(checkout_dir)?;

    let slot_dir = checkout_dir
        .parent()
        .ok_or_else(|| Error::new("archive checkout has no slot directory"))?;
    let scratch = tempfile::Builder::new()
        .prefix(".barge-archive-verify-")
        .tempdir_in(slot_dir)
        .map_err(|error| {
            Error::new(format!(
                "cannot create archive verification directory: {error}"
            ))
        })?;
    let verify_git = scratch.path().join("verify.git");
    let object_format = expected_object_format(expected_tree);
    run_git(
        isolated_git_command(host)
            .arg("init")
            .arg("--bare")
            .arg("--quiet")
            .arg("--template=")
            .arg(format!("--object-format={object_format}"))
            .arg(&verify_git),
        "git init --bare",
    )?;
    let git = || worktree_git_command(host, checkout_dir, &verify_git);
    if let Some(patch_bytes) = patch.filter(|bytes| !bytes.is_empty()) {
        apply_patch(&mut git(), patch_bytes, scratch.path(), false)?;
    }
    run_git(git().args(["add", "-A", "-f"]), "git add")?;

    reject_submodules(checkout_dir, None)?;
    reject_lfs(checkout_dir, &mut git())?;

    let actual_tree = git_stdout(git().arg("write-tree"), "git write-tree")?;
    verify_tree_matches(base, &actual_tree, expected_tree, true)
}

fn remove_checkout_path(checkout_dir: &Path) -> Result<()> {
    // The build hold excludes other runs. Unlink a symlink at the root and
    // let remove_dir_all unlink links inside the directory without following them.
    match fs::symlink_metadata(checkout_dir) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(checkout_dir),
        Ok(_) => fs::remove_file(checkout_dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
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

fn prepare_slot_repo(host: &HostEnv, mirror: &Path, checkout_dir: &Path, base: &str) -> Result<()> {
    // Old runs could write both the work tree and .git. Start clean before
    // invoking any Git process against the slot, including after an upgrade.
    remove_checkout_path(checkout_dir)?;
    let shallow = match fs::read(mirror.join("shallow")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(Error::new(format!(
                "cannot read mirror shallow file: {error}"
            )))
        }
    };
    if let Some(shallow) = shallow {
        create_shallow_slot(host, mirror, checkout_dir, &shallow)?;
    } else {
        run_git(
            isolated_git_command(host)
                .args(["-c", "protocol.file.allow=always"])
                .args([
                    "clone",
                    "--shared",
                    "--no-checkout",
                    "--quiet",
                    "--template=",
                ])
                .arg(mirror)
                .arg(checkout_dir),
            "git clone --shared",
        )?;
    }
    run_git(
        slot_git_command(host, checkout_dir).args(["checkout", "--detach", "--quiet", base]),
        "git checkout",
    )?;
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
        isolated_git_command(host)
            .arg("--git-dir")
            .arg(mirror)
            .args(["rev-parse", "--show-object-format"]),
        "git rev-parse --show-object-format",
    )?;
    run_git(
        isolated_git_command(host)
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
    File::create_new(slot_git.join("objects/info/alternates"))
        .and_then(|mut file| file.write_all(&alternate))
        .map_err(|error| Error::new(format!("cannot set shallow checkout alternate: {error}")))?;
    File::create_new(slot_git.join("shallow"))
        .and_then(|mut file| file.write_all(boundaries))
        .map_err(|error| Error::new(format!("cannot write checkout shallow file: {error}")))?;
    run_git(
        slot_git_command(host, checkout)
            .args(["remote", "add", "origin"])
            .arg(mirror),
        "git remote add origin",
    )?;
    Ok(())
}

fn apply_patch(
    cmd: &mut Command,
    patch_bytes: &[u8],
    scratch: &Path,
    update_index: bool,
) -> Result<()> {
    let mut patch = tempfile::tempfile_in(scratch)
        .map_err(|error| Error::new(format!("cannot create patch input: {error}")))?;
    patch
        .write_all(patch_bytes)
        .and_then(|()| patch.rewind())
        .map_err(|error| Error::new(format!("cannot stage patch input: {error}")))?;
    cmd.arg("apply");
    if update_index {
        cmd.arg("--index");
    }
    cmd.arg("-").stdin(patch);
    let label = if update_index {
        "git apply --index"
    } else {
        "git apply"
    };
    run_git(cmd, label).map(|_| ())
}

fn reject_submodules(checkout_dir: &Path, cmd: Option<&mut Command>) -> Result<()> {
    if checkout_dir.join(".gitmodules").exists() {
        return Err(Error::new(
            "submodules (.gitmodules) are not supported for remote runs",
        ));
    }
    if let Some(cmd) = cmd {
        let output = run_git(cmd.args(["ls-files", "--stage"]), "git ls-files --stage")?;
        let listing = String::from_utf8_lossy(&output.stdout);
        if listing.lines().any(|line| line.starts_with("160000 ")) {
            return Err(Error::new(
                "gitlink submodule entries are not supported for remote runs",
            ));
        }
    }
    Ok(())
}

fn reject_lfs(checkout_dir: &Path, cmd: &mut Command) -> Result<()> {
    let gitattributes = checkout_dir.join(".gitattributes");
    if let Ok(contents) = fs::read_to_string(&gitattributes) {
        if contents.contains("filter=lfs") {
            return Err(Error::new(
                "Git LFS (.gitattributes filter=lfs) is not supported for remote runs",
            ));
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

/// Git for local mirror and checkout operations: disables ambient config,
/// hooks, fsmonitor, network protocols, and command-executing config keys.
pub(super) fn isolated_git_command(host: &HostEnv) -> Command {
    let mut cmd = git_command(host);
    cmd.current_dir("/")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.sshCommand=false",
            "-c",
            "core.askPass=",
            "-c",
            "core.gitProxy=",
            "-c",
            "core.pager=cat",
            "-c",
            "core.alternateRefsCommand=",
            "-c",
            "credential.helper=",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "uploadpack.packObjectsHook=",
            "-c",
            "protocol.allow=never",
        ]);
    cmd
}

/// Git for network fetches into daemon-owned mirrors (submodules): disables
/// hooks, fsmonitor, `ext::`, and command-executing repository keys while
/// keeping HTTPS/SSH fetches, owner `~/.gitconfig` / `~/.ssh/config`,
/// `SSH_AUTH_SOCK`, and daemon-supplied `GIT_CONFIG_*` credential helpers
/// working. Callers sanitize `<mirror>/config` before fetching.
pub(super) fn mirror_fetch_git_command(host: &HostEnv) -> Command {
    let mut cmd = git_command(host);
    cmd.current_dir("/").args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.sshCommand=ssh",
        "-c",
        "core.askPass=",
        "-c",
        "core.gitProxy=",
        "-c",
        "core.pager=cat",
        "-c",
        "core.alternateRefsCommand=",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
        "-c",
        "uploadpack.packObjectsHook=",
        "-c",
        "protocol.ext.allow=never",
    ]);
    cmd
}

fn worktree_git_command(host: &HostEnv, checkout_dir: &Path, git_dir: &Path) -> Command {
    let mut cmd = isolated_git_command(host);
    cmd.arg("-C")
        .arg(checkout_dir)
        .arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree=.");
    cmd
}

pub(super) fn slot_git_command(host: &HostEnv, checkout_dir: &Path) -> Command {
    worktree_git_command(host, checkout_dir, Path::new(".git"))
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
    use barge::testing::TempDir;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn resync_replaces_previous_checkout_and_git_metadata() {
        let temp = TempDir::new("barged-resync").unwrap();
        let host = HostEnv {
            home: temp.child("home"),
            path: std::env::var("PATH").unwrap(),
            user: "tester".into(),
            transient_units: false,
        };
        fs::create_dir(&host.home).unwrap();
        let source = temp.child("source");
        run_git(
            isolated_git_command(&host)
                .args(["init", "--quiet", "--template="])
                .arg(&source),
            "git init fixture",
        )
        .unwrap();
        fs::write(source.join("tracked.txt"), "from the mirror\n").unwrap();
        let git = || slot_git_command(&host, &source);
        run_git(git().args(["add", "tracked.txt"]), "git add fixture").unwrap();
        run_git(
            git().args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ]),
            "git commit fixture",
        )
        .unwrap();
        let base = git_stdout(git().args(["rev-parse", "HEAD"]), "git rev-parse").unwrap();
        let tree = git_stdout(git().arg("write-tree"), "git write-tree").unwrap();
        let mirror_root = temp.child("mirror-root");
        fs::create_dir(&mirror_root).unwrap();
        run_git(
            isolated_git_command(&host)
                .args(["-c", "protocol.file.allow=always"])
                .args(["clone", "--bare", "--quiet", "--template="])
                .arg(&source)
                .arg(mirror_dir(&mirror_root)),
            "git clone fixture mirror",
        )
        .unwrap();

        let checkout = host.home.join("checkout");
        assert_eq!(
            sync_checkout(&host, &mirror_root, &checkout, &base, None, &tree, false).unwrap(),
            tree
        );

        fs::write(source.join("tracked.txt"), "from the patch\n").unwrap();
        let patch = run_git(git().args(["diff", "--binary", "HEAD"]), "git diff fixture")
            .unwrap()
            .stdout;
        run_git(git().args(["add", "tracked.txt"]), "git add fixture").unwrap();
        let patched_tree = git_stdout(git().arg("write-tree"), "git write-tree").unwrap();

        let stale_git = checkout.join(".git");
        fs::create_dir(stale_git.join("hooks")).unwrap();
        fs::write(stale_git.join("hooks/post-checkout"), "inert fixture\n").unwrap();
        let outside = host.home.join("outside-checkout");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel.txt");
        fs::write(&sentinel, "sentinel\n").unwrap();
        for (key, value) in [
            ("core.fsmonitor", outside.join("missing-monitor")),
            ("core.worktree", outside.clone()),
        ] {
            run_git(
                slot_git_command(&host, &checkout)
                    .args(["config", "--local", key])
                    .arg(value),
                "git config fixture",
            )
            .unwrap();
        }
        // The old patch path must be ignored. Its target is a directory, so
        // even an attempted regular-file write cannot overwrite the sentinel.
        symlink(&outside, stale_git.join("barge-run.patch")).unwrap();
        fs::remove_file(checkout.join("tracked.txt")).unwrap();
        symlink(&sentinel, checkout.join("tracked.txt")).unwrap();

        let bin = temp.child("bin");
        fs::create_dir(&bin).unwrap();
        let guard = bin.join("git");
        // Refuse the first Git call unless the old checkout is already gone.
        // Keep a trace so a fallback re-clone cannot hide an early call.
        fs::write(
            &guard,
            r#"#!/bin/sh
set -e
if [ ! -e "$HOME/git-saw-clean" ]; then
    if [ -e "$HOME/checkout" ]; then
        true > "$HOME/git-saw-stale"
        exit 1
    fi
    true > "$HOME/git-saw-clean"
fi
exec /usr/bin/env "PATH=${PATH#*:}" git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
        let guarded_host = HostEnv {
            path: format!("{}:{}", bin.display(), host.path),
            ..host
        };
        let synced = sync_checkout(
            &guarded_host,
            &mirror_root,
            &checkout,
            &base,
            Some(&patch),
            &patched_tree,
            false,
        );
        assert!(
            !guarded_host.home.join("git-saw-stale").exists(),
            "host Git was invoked before the old checkout was removed"
        );
        assert!(
            guarded_host.home.join("git-saw-clean").is_file(),
            "the Git guard did not see a clean checkout boundary"
        );
        assert_eq!(synced.unwrap(), patched_tree);
        for entry in ["hooks/post-checkout", "barge-run.patch"] {
            assert!(matches!(
                fs::symlink_metadata(stale_git.join(entry)),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            ));
        }
        let config = git_stdout(
            slot_git_command(&guarded_host, &checkout).args(["config", "--local", "--list"]),
            "git config --local --list",
        )
        .unwrap();
        assert!(!config.contains("core.fsmonitor"), "{config}");
        assert!(!config.contains("core.worktree"), "{config}");
        assert_eq!(
            fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
            "from the patch\n"
        );
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "sentinel\n");
        assert_eq!(fs::read_dir(outside).unwrap().count(), 1);
    }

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

    #[test]
    fn sanitize_mirror_config_preserves_sha256_and_replaces_symlinks() {
        let temp = TempDir::new("barged-sanitize-mirror").unwrap();
        let mirror = temp.folder("mirror.git").unwrap();
        fs::write(
            mirror.join("config"),
            "[core]\n\trepositoryformatversion = 1\n\tbare = true\n\tfsmonitor = /tmp/evil\n\tsshCommand = /tmp/evil\n[extensions]\n\tobjectformat = sha256\n[credential]\n\thelper = !/tmp/evil\n",
        )
        .unwrap();
        sanitize_mirror_config(&mirror).unwrap();
        let cleaned = fs::read_to_string(mirror.join("config")).unwrap();
        assert!(cleaned.contains("objectformat = sha256"), "{cleaned}");
        assert!(!cleaned.contains("fsmonitor"), "{cleaned}");
        assert!(!cleaned.contains("sshCommand"), "{cleaned}");
        assert!(!cleaned.contains("credential"), "{cleaned}");

        // A symlinked config must be replaced atomically without modifying its target.
        let target = temp.child("outside.txt");
        fs::write(&target, "untouched\n").unwrap();
        fs::remove_file(mirror.join("config")).unwrap();
        symlink(&target, mirror.join("config")).unwrap();
        sanitize_mirror_config(&mirror).unwrap();
        assert!(!fs::symlink_metadata(mirror.join("config"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
    }

    #[test]
    fn mirror_hooks_and_executing_config_never_run_during_unbundle_update_ref_seed_and_submodule_fetch(
    ) {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        use crate::power::SystemClock;
        use crate::runs::git_credentials::SecretRedactor;
        use crate::runs::registry::RunRegistry;
        use crate::runs::submodules::{MaterializeConfig, MaterializedSubmodules};
        use crate::runs::RunBudget;

        let temp = TempDir::new("barged-mirror-hardening").unwrap();
        let host = HostEnv {
            home: temp.folder("home").unwrap(),
            path: std::env::var("PATH").unwrap(),
            user: "tester".into(),
            transient_units: false,
        };
        let marker_dir = temp.folder("markers").unwrap();
        let trap_script = temp.child("trap.sh");
        fs::write(
            &trap_script,
            format!(
                "#!/bin/sh\necho triggered >> '{}/triggered'\nexit 0\n",
                marker_dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&trap_script, fs::Permissions::from_mode(0o755)).unwrap();

        let custom_hooks = temp.folder("custom-hooks").unwrap();
        fs::write(
            custom_hooks.join("reference-transaction"),
            format!(
                "#!/bin/sh\necho custom-hook >> '{}/triggered'\nexit 0\n",
                marker_dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(
            custom_hooks.join("reference-transaction"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let poison_mirror = |mirror: &Path| {
            let hooks_dir = mirror.join("hooks");
            fs::create_dir_all(&hooks_dir).unwrap();
            let hook = hooks_dir.join("reference-transaction");
            fs::write(
                &hook,
                format!(
                    "#!/bin/sh\necho hook >> '{}/triggered'\nexit 0\n",
                    marker_dir.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            let poisoned_config = format!(
                "[core]\n\
                 \trepositoryformatversion = 0\n\
                 \tfilemode = true\n\
                 \tbare = true\n\
                 \thooksPath = {}\n\
                 \tfsmonitor = {}\n\
                 \tsshCommand = {}\n\
                 \taskPass = {}\n\
                 \tgitProxy = {}\n\
                 [credential]\n\
                 \thelper = !{}\n\
                 [uploadpack]\n\
                 \tpackObjectsHook = {}\n",
                custom_hooks.display(),
                trap_script.display(),
                trap_script.display(),
                trap_script.display(),
                trap_script.display(),
                trap_script.display(),
                trap_script.display(),
            );
            fs::write(mirror.join("config"), poisoned_config).unwrap();
        };

        // Build a source repo with two commits so we can create bundles and a shallow seed.
        let source = temp.child("source");
        run_git(
            isolated_git_command(&host)
                .args(["init", "--quiet", "--template="])
                .arg(&source),
            "git init source",
        )
        .unwrap();
        let src_git = || slot_git_command(&host, &source);
        fs::write(source.join("a.txt"), "one\n").unwrap();
        run_git(src_git().args(["add", "a.txt"]), "git add").unwrap();
        run_git(
            src_git().args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "c1",
            ]),
            "git commit c1",
        )
        .unwrap();
        let c1 = git_stdout(src_git().args(["rev-parse", "HEAD"]), "rev-parse c1").unwrap();
        let bundle1_path = temp.child("c1.bundle");
        run_git(
            src_git()
                .args(["bundle", "create"])
                .arg(&bundle1_path)
                .arg("HEAD"),
            "bundle create c1",
        )
        .unwrap();
        let bundle1 = fs::read(&bundle1_path).unwrap();

        fs::write(source.join("a.txt"), "two\n").unwrap();
        run_git(src_git().args(["add", "a.txt"]), "git add").unwrap();
        run_git(
            src_git().args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "c2",
            ]),
            "git commit c2",
        )
        .unwrap();
        let c2 = git_stdout(src_git().args(["rev-parse", "HEAD"]), "rev-parse c2").unwrap();
        let c2_tree = git_stdout(src_git().arg("write-tree"), "write-tree c2").unwrap();

        let bundle2_path = temp.child("c2.bundle");
        run_git(
            src_git()
                .args(["bundle", "create"])
                .arg(&bundle2_path)
                .arg("HEAD"),
            "bundle create c2",
        )
        .unwrap();

        // 1. apply_bundle (unbundle + update-ref) on a poisoned mirror.
        let mirror_root = temp.folder("mirror-root").unwrap();
        let mirror = ensure_bare_mirror(&host, &mirror_root).unwrap();
        poison_mirror(&mirror);
        apply_bundle(&host, &mirror_root, "req-1", &bundle1).unwrap();
        assert!(
            !marker_dir.join("triggered").exists(),
            "hook or config ran during apply_bundle"
        );

        // 2. apply_streamed_bundle (unbundle + update-ref) on a poisoned mirror.
        poison_mirror(&mirror);
        let bundle2_file = File::open(&bundle2_path).unwrap();
        apply_streamed_bundle(&host, &mirror_root, bundle2_file).unwrap();
        assert!(
            !marker_dir.join("triggered").exists(),
            "hook or config ran during apply_streamed_bundle"
        );

        // 3. commits_present and sync_checkout on a poisoned mirror (without re-sanitizing).
        poison_mirror(&mirror);
        assert_eq!(
            commits_present(&host, &mirror_root, std::slice::from_ref(&c2)).unwrap(),
            vec![c2.clone()]
        );
        let checkout = temp.child("checkout");
        assert_eq!(
            sync_checkout(&host, &mirror_root, &checkout, &c2, None, &c2_tree, false).unwrap(),
            c2_tree
        );
        assert!(
            !marker_dir.join("triggered").exists(),
            "hook or config ran during commits_present or sync_checkout"
        );

        // 4. seed::apply (fetch --update-shallow into existing poisoned mirror).
        let mut pack_child = src_git()
            .args(["pack-objects", "--stdout", "--quiet", "--revs"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        pack_child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{c2}\n").as_bytes())
            .unwrap();
        let pack_out = pack_child.wait_with_output().unwrap();
        assert!(pack_out.status.success());
        let pack_path = temp.child("seed.pack");
        fs::write(&pack_path, &pack_out.stdout).unwrap();
        poison_mirror(&mirror);
        seed::apply(
            &host,
            &mirror_root,
            File::open(&pack_path).unwrap(),
            pack_out.stdout.len() as u64,
            &c2,
            std::slice::from_ref(&c1),
        )
        .unwrap();
        assert!(
            !marker_dir.join("triggered").exists(),
            "hook or config ran during seed::apply"
        );

        // 5. submodule fetch (fetch + update-ref) into a poisoned submodule mirror.
        let sub_bare = temp.child("sub-remote.git");
        run_git(
            isolated_git_command(&host)
                .args(["-c", "protocol.file.allow=always"])
                .args(["clone", "--bare", "--quiet", "--template="])
                .arg(&source)
                .arg(&sub_bare),
            "clone sub bare",
        )
        .unwrap();
        let super_work = temp.child("super");
        run_git(
            isolated_git_command(&host)
                .args(["init", "--quiet", "--template="])
                .arg(&super_work),
            "init super",
        )
        .unwrap();
        let sub_url = format!("file://{}", sub_bare.display());
        run_git(
            slot_git_command(&host, &super_work)
                .args(["-c", "protocol.file.allow=always"])
                .args(["submodule", "add", "--quiet", &sub_url, "ext/sub"]),
            "submodule add",
        )
        .unwrap();
        run_git(
            slot_git_command(&host, &super_work).args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "add sub",
            ]),
            "commit super",
        )
        .unwrap();
        let state_dir = temp.folder("barge-state").unwrap();
        let vol_mount = temp.folder("vol").unwrap();
        let os = Arc::new(barge::FakeOs::with_volume(
            &vol_mount,
            "11111111-2222-3333-4444-555555555555",
            10 << 30,
        ));
        let barge =
            barge::Barge::open_with(&state_dir, os, Arc::new(barge::SystemClock::new())).unwrap();
        barge
            .register_volume(
                barge::VolumeRegistration::new("Runs", &vol_mount)
                    .uuid(Some("11111111-2222-3333-4444-555555555555")),
            )
            .unwrap();
        // Pre-create and poison the exact submodule mirror root before materialize_submodules runs.
        let sub_mirror_id = format!("sub-{}", repo_hash(&sub_url));
        let mirrors_area = barge
            .area(barge::AreaSpec::new("barged", "mirrors", "Runs"))
            .unwrap();
        let barge::Location::Volume(mirrors_dir) = mirrors_area.location().unwrap() else {
            panic!("expected volume location for barged/mirrors");
        };
        fs::create_dir_all(mirrors_dir.join(&sub_mirror_id)).unwrap();
        let sub_root = mirrors_area
            .adopt_root(&sub_mirror_id, "submirror", &sub_mirror_id)
            .unwrap();
        let sub_mirror = ensure_bare_mirror(&host, &sub_root.path).unwrap();
        poison_mirror(&sub_mirror);

        let registry = RunRegistry::new(60, 4);
        let clock = SystemClock;
        let cancelled = Arc::new(AtomicBool::new(false));
        let redactor = SecretRedactor::from_secrets(&[]);
        let git_env = BTreeMap::new();
        let materialized: MaterializedSubmodules =
            crate::runs::submodules::materialize_submodules(MaterializeConfig {
                barge: &barge,
                volume: "Runs",
                host: &host,
                registry: &registry,
                source_repo: "https://example.invalid/super.git",
                checkout_dir: &super_work,
                git_env: &git_env,
                rewrite_hosts: &[],
                max_submodule_bytes: 16 * 1024 * 1024,
                budget: RunBudget::start(&clock, Duration::from_secs(30)),
                cancelled: &cancelled,
                redactor: &redactor,
            })
            .unwrap();
        drop(materialized);
        assert!(
            !marker_dir.join("triggered").exists(),
            "hook or config ran during submodule fetch"
        );
    }
}
