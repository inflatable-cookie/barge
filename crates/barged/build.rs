//! Compiles the tiny static, zero-libc Linux container helper
//! (`src/runs/exec_helper_linux.rs`) into `$OUT_DIR/barged-exec-static` so
//! `barged` can embed it and execute commands inside any Linux container image
//! (including shell-less / distroless / `FROM scratch` images without glibc or
//! Python).

use std::env;
use std::path::PathBuf;
use std::process::Command;

// Shared with `barge-cli`: the commit stamp for `--version`, with its unit
// tests in `barge-machine`.
#[path = "../barge-machine/src/build_commit.rs"]
mod build_commit;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    build_commit::stamp();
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
