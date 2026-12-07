use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Error, Result};

pub(crate) fn common_dir(directory: &Path) -> Result<Option<PathBuf>> {
    if !directory.is_dir() {
        return Ok(None);
    }
    let directory = fs::canonicalize(directory).map_err(|source| {
        Error::io(
            "cannot resolve the Git working directory",
            directory,
            &source,
        )
    })?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&directory)
        .args(["rev-parse", "--git-common-dir"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .map_err(|source| Error::io_message(format!("cannot run git: {source}")))?;
    if !output.status.success() {
        if !directory.join(".git").exists() {
            return Ok(None);
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::io_message(format!(
            "git rev-parse --git-common-dir in {} failed: {stderr}",
            directory.display()
        )));
    }
    let text = String::from_utf8(output.stdout).map_err(|_| {
        Error::unknown_state("git returned a path or other output that is not UTF-8")
    })?;
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() {
        return Err(Error::unknown_state(
            "git returned an empty common directory path",
        ));
    }
    let path = PathBuf::from(text);
    let path = if path.is_absolute() {
        path
    } else {
        directory.join(path)
    };
    fs::canonicalize(&path)
        .map(Some)
        .map_err(|source| Error::io("cannot resolve the Git common directory", &path, &source))
}
