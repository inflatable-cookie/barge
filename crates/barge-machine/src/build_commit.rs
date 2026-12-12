//! Stamp a binary with the commit it was built from, for `--version`.
//!
//! This file is the one implementation shared by the `barge-cli` and
//! `barged` build scripts, which include it with `#[path]`. It also lives
//! in this library so `cargo test` exercises its branches.
//!
//! `BARGE_BUILD_COMMIT` in the build environment wins (the podman build in
//! `docs/install-barged.md` sets it from the host checkout). Otherwise git
//! names the commit, with `-dirty` for tracked changes. A source tree with
//! no git history (for example a `git archive` build) reports `unknown`.
//!
//! The stamp must not go stale on an incremental build, so [`stamp`] asks
//! cargo to rerun the build script when HEAD's ref moves (the ref file or
//! `packed-refs`), when the index changes, or when any tracked file changes
//! (which is what `-dirty` depends on).

use std::process::Command;

/// Resolve the commit stamp from the environment override and git's answers.
///
/// `env_value` is the raw `BARGE_BUILD_COMMIT` value, `git_short` the output
/// of `git rev-parse --short=12 HEAD`, and `dirty` whether tracked files
/// differ from HEAD.
pub(crate) fn resolve_commit(
    env_value: Option<&str>,
    git_short: Option<&str>,
    dirty: bool,
) -> String {
    if let Some(value) = valid_env_commit(env_value) {
        return value;
    }
    match git_short {
        Some(short)
            if !short.is_empty()
                && short.len() <= 64
                && short.chars().all(|ch| ch.is_ascii_hexdigit()) =>
        {
            if dirty {
                format!("{short}-dirty")
            } else {
                short.to_owned()
            }
        }
        _ => "unknown".to_owned(),
    }
}

fn valid_env_commit(env_value: Option<&str>) -> Option<String> {
    let value = env_value?.trim();
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' || ch == '_');
    valid.then(|| value.to_owned())
}

/// Print the cargo directives that stamp the build and keep the stamp fresh.
pub(crate) fn stamp() {
    println!("cargo:rerun-if-env-changed=BARGE_BUILD_COMMIT");
    let env_value = std::env::var("BARGE_BUILD_COMMIT").ok();
    let short = git(&["rev-parse", "--short=12", "HEAD"]);
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty());
    let commit = resolve_commit(env_value.as_deref(), short.as_deref(), dirty);
    println!("cargo:rustc-env=BARGE_BUILD_COMMIT={commit}");
    for path in rerun_paths() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

/// Paths whose change must restamp the binary: HEAD, the ref it resolves to
/// (a commit on a branch moves the ref file, or `packed-refs` when the ref
/// is packed, not HEAD), the index (the tracked set), and every tracked
/// file (what `-dirty` depends on). Empty outside a git checkout.
fn rerun_paths() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for name in ["HEAD", "packed-refs", "index"] {
        if let Some(path) = git_path(name) {
            paths.push(path);
        }
    }
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(path) = git_path(&reference) {
            paths.push(path);
        }
    }
    if let Some(toplevel) = git(&["rev-parse", "--show-toplevel"]) {
        let root = std::path::PathBuf::from(toplevel);
        if let Some(files) = git_z(&root, &["ls-files", "-z"]) {
            for file in files.split('\0') {
                if !file.is_empty() {
                    paths.push(root.join(file));
                }
            }
        }
    }
    paths
}

fn git_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from(git(&["rev-parse", "--git-path", name])?);
    // `--git-path` may answer relative to the build script's directory.
    Some(if path.is_absolute() {
        path
    } else {
        std::env::current_dir().ok()?.join(path)
    })
}

fn git(arguments: &[&str]) -> Option<String> {
    let text = git_raw(None, arguments)?;
    let text = String::from_utf8_lossy(&text).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn git_z(directory: &std::path::Path, arguments: &[&str]) -> Option<String> {
    let bytes = git_raw(Some(directory), arguments)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn git_raw(directory: Option<&std::path::Path>, arguments: &[&str]) -> Option<Vec<u8>> {
    let mut command = Command::new("git");
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    let output = command.args(arguments).output().ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins_over_git() {
        assert_eq!(
            resolve_commit(Some("abc1234"), Some("da2da93530c5"), true),
            "abc1234"
        );
        assert_eq!(
            resolve_commit(Some("abc1234-dirty"), None, false),
            "abc1234-dirty"
        );
    }

    #[test]
    fn env_override_is_trimmed() {
        assert_eq!(resolve_commit(Some("  abc1234  "), None, false), "abc1234");
    }

    #[test]
    fn empty_env_falls_through_to_git() {
        assert_eq!(
            resolve_commit(Some(""), Some("da2da93530c5"), false),
            "da2da93530c5"
        );
        assert_eq!(
            resolve_commit(Some("   "), Some("da2da93530c5"), false),
            "da2da93530c5"
        );
        assert_eq!(resolve_commit(Some(""), None, false), "unknown");
    }

    #[test]
    fn invalid_env_falls_through_to_git() {
        for invalid in ["abc 123", "abc/123", "abc;rm", "abc\n123", "abc:1"] {
            assert_eq!(
                resolve_commit(Some(invalid), Some("da2da93530c5"), false),
                "da2da93530c5",
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn overlong_env_falls_through_to_git() {
        let long = "a".repeat(65);
        assert_eq!(
            resolve_commit(Some(&long), Some("da2da93530c5"), false),
            "da2da93530c5"
        );
        let exact = "a".repeat(64);
        assert_eq!(resolve_commit(Some(&exact), None, false), exact);
    }

    #[test]
    fn git_short_names_the_commit() {
        assert_eq!(
            resolve_commit(None, Some("da2da93530c5"), false),
            "da2da93530c5"
        );
    }

    #[test]
    fn dirty_tree_adds_the_suffix() {
        assert_eq!(
            resolve_commit(None, Some("da2da93530c5"), true),
            "da2da93530c5-dirty"
        );
    }

    #[test]
    fn missing_or_invalid_git_output_is_unknown() {
        assert_eq!(resolve_commit(None, None, false), "unknown");
        assert_eq!(resolve_commit(None, None, true), "unknown");
        assert_eq!(resolve_commit(None, Some(""), false), "unknown");
        assert_eq!(resolve_commit(None, Some("not-hex!"), false), "unknown");
        assert_eq!(
            resolve_commit(None, Some(&"a".repeat(65)), false),
            "unknown"
        );
    }
}
