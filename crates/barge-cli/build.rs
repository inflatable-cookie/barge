//! Stamp the binary with the commit it was built from.
//!
//! `BARGE_BUILD_COMMIT` in the build environment wins (the podman build in
//! `docs/install-barged.md` sets it from the host checkout). Otherwise git
//! names the commit, with `-dirty` for tracked changes. A source tree with
//! no git history (for example a `git archive` build) reports `unknown`.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=BARGE_BUILD_COMMIT");
    let commit = env_commit()
        .or_else(git_commit)
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=BARGE_BUILD_COMMIT={commit}");
    if let Some(head) = git_head_path() {
        println!("cargo:rerun-if-changed={}", head.display());
    }
}

fn env_commit() -> Option<String> {
    let value = std::env::var("BARGE_BUILD_COMMIT").ok()?;
    let value = value.trim();
    let valid = !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' || ch == '_');
    valid.then(|| value.to_owned())
}

fn git(arguments: &[&str]) -> Option<String> {
    let output = Command::new("git").args(arguments).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn git_commit() -> Option<String> {
    let short = git(&["rev-parse", "--short=12", "HEAD"])?;
    if !short.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty());
    Some(if dirty {
        format!("{short}-dirty")
    } else {
        short
    })
}

fn git_head_path() -> Option<std::path::PathBuf> {
    let directory = git(&["rev-parse", "--git-dir"])?;
    let path = std::path::PathBuf::from(directory).join("HEAD");
    path.is_file().then_some(path)
}
