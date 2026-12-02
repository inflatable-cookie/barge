//! Shallow/alternates submodule checkout against shared bare mirrors.

use std::fs;
use std::io;
use std::path::Path;

use crate::runs::exec::HostEnv;
use crate::runs::git::{git_command, git_stdout, run_git};
use crate::runs::submodules::url::ensure_no_symlinks;
use crate::{Error, Result};

/// Check out commit `oid` from `mirror` at `sub_dir` using `objects/info/alternates`
/// and shallow boundaries so no submodule objects are copied into the slot.
pub(super) fn checkout_submodule(
    host: &HostEnv,
    parent_dir: &Path,
    rel_path: &str,
    sub_dir: &Path,
    mirror: &Path,
    safe_url: &str,
    oid: &str,
) -> Result<()> {
    ensure_no_symlinks(parent_dir, rel_path)?;
    clear_existing_target(sub_dir)?;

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

fn clear_existing_target(sub_dir: &Path) -> Result<()> {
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
    Ok(())
}
