//! Helpers for fixtures that publish a fake program and then run it.
//!
//! The unit tests and the integration tests of this crate share this file, so
//! it uses `std` alone and no crate state.

use std::io::{self, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static STAGED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Publish the shell script `body` at `path` with `mode`, written beside it and
/// renamed into place once it is complete.
///
/// `exec` refuses a file while any process still holds a descriptor that writes
/// it (`ETXTBSY`), and a descriptor this process holds is inherited by every
/// child that another test thread forks until that child execs. A short-lived
/// `sh` writes the staged file instead, so no writer of the program outlives
/// this call: a test that runs the program cannot be refused because a
/// neighbouring test spawned a process at the wrong moment.
pub(crate) fn publish_script(path: &Path, body: &str, mode: u32) -> io::Result<()> {
    let Some(name) = path.file_name() else {
        return Err(io::Error::other(format!(
            "publish {}: the path names no file",
            path.display()
        )));
    };
    let staged = path.with_file_name(format!(
        ".{}.{}-{}.staged",
        name.to_string_lossy(),
        std::process::id(),
        STAGED_COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = write_from_child(&staged, body, mode) {
        remove(&staged);
        return Err(io::Error::other(format!(
            "publish {}: {error}",
            path.display()
        )));
    }
    std::fs::rename(&staged, path).inspect_err(|_| remove(&staged))
}

fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Write the bytes with `sh`, so that this process never owns the executable.
fn write_from_child(staged: &Path, body: &str, mode: u32) -> io::Result<()> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod \"$2\" \"$1\"", "barge"])
        .arg(staged)
        .arg(format!("{mode:o}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let written = match child.stdin.take() {
        Some(mut stdin) => {
            let written = stdin.write_all(body.as_bytes());
            drop(stdin);
            written
        }
        None => Ok(()),
    };
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    written
}
