//! Compiles the tiny static, zero-libc Linux container helper
//! (`src/runs/exec_helper_linux.rs`) into `$OUT_DIR/barged-exec-static` so
//! `barged` can embed it and execute commands inside any Linux container image
//! (including shell-less / distroless / `FROM scratch` images without glibc or
//! Python).

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    stamp_build_commit();
    println!("cargo::rerun-if-changed=src/runs/exec_helper_linux.rs");
    println!("cargo::rustc-check-cfg=cfg(has_static_exec_helper)");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return Ok(());
    }

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if arch != "x86_64" && arch != "aarch64" {
        return Ok(());
    }

    let rustc = env::var("RUSTC")?;
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let out_bin = out_dir.join("barged-exec-static");

    let mut cmd = Command::new(&rustc);
    cmd.args([
        "--edition=2021",
        "--crate-type=bin",
        "-C",
        "opt-level=s",
        "-C",
        "strip=symbols",
        "-C",
        "panic=abort",
        "-C",
        "relocation-model=static",
        "-C",
        "linker-flavor=ld.lld",
        "-C",
        "linker=rust-lld",
        "-C",
        "link-arg=-static",
        "-C",
        "link-arg=-nostdlib",
        "-o",
    ])
    .arg(&out_bin)
    .arg("src/runs/exec_helper_linux.rs");

    if let Ok(target) = env::var("TARGET") {
        cmd.args(["--target", &target]);
    }

    let output = cmd.output()?;
    if !output.status.success() {
        return Err(format!(
            "failed to compile static Linux exec helper:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        )
        .into());
    }
    println!("cargo::rustc-cfg=has_static_exec_helper");
    Ok(())
}

/// Stamp the binary with the commit it was built from, for `--version`.
///
/// `BARGE_BUILD_COMMIT` in the build environment wins (the podman build in
/// `docs/install-barged.md` sets it from the host checkout). Otherwise git
/// names the commit, with `-dirty` for tracked changes. A source tree with
/// no git history (for example a `git archive` build) reports `unknown`.
fn stamp_build_commit() {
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
    let value = env::var("BARGE_BUILD_COMMIT").ok()?;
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

fn git_head_path() -> Option<PathBuf> {
    let directory = git(&["rev-parse", "--git-dir"])?;
    let path = PathBuf::from(directory).join("HEAD");
    path.is_file().then_some(path)
}
