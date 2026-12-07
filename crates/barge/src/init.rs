//! Retired `AGENTS.local.md` workflow support: notices, stale checks, and `--remove`.
//!
//! `barge init` no longer generates per-repository `AGENTS.local.md` files.
//! Instead, agents rely on the globally installed `barge` skill and account-level
//! scratch defaults. This module preserves detection and cleanup for legacy
//! `AGENTS.local.md` files, `info/exclude` entries, `workflow` bindings, and
//! committed pointer lines without ever writing committed files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use crate::bindings::{self, BindingKind, BindingRecord, BindingTarget};
use crate::error::{Error, Result};
use crate::state::publish;
use crate::Barge;

/// Legacy local scratch file previously written by `barge init`.
pub const LOCAL_FILE: &str = "AGENTS.local.md";

/// Committed instructions file that may still carry a pointer or legacy block.
pub const COMMITTED_FILE: &str = "AGENTS.md";

/// Legacy pointer line that `barge init` used to request in `AGENTS.md`.
pub const POINTER_LINE: &str = "Machine-specific scratch locations are in AGENTS.local.md, written by barge init and never committed; read it if it exists.";

/// Marker opening a legacy inline `barge:workflow` block in `AGENTS.md`.
pub const START_MARKER: &str = "<!-- barge:workflow:start -->";

/// Marker closing a legacy inline `barge:workflow` block in `AGENTS.md`.
pub const END_MARKER: &str = "<!-- barge:workflow:end -->";

/// Repository-root anchored line previously written to `.git/info/exclude`.
const EXCLUDE_ENTRY: &str = "/AGENTS.local.md";

/// Guidance printed by `barge init`.
pub const RETIRED_NOTICE: &str = "barge init is retired and no longer writes AGENTS.local.md; install the global skill with `barge skill install` and configure defaults with `barge scratch defaults`";

/// Report returned by [`Barge::init`] and [`Barge::init_remove`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitReport {
    pub retired: bool,
    pub notice: String,
    pub path: PathBuf,
    pub removed_file: bool,
    pub removed_exclude: bool,
    pub removed_binding: bool,
    pub stale: bool,
    pub warnings: Vec<String>,
}

/// Read-only report returned by [`Barge::init_check`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitCheck {
    pub path: PathBuf,
    pub stale: bool,
    pub local_file_present: bool,
    pub exclude_present: bool,
    pub binding_present: bool,
    pub committed_pointer_present: bool,
    pub warnings: Vec<String>,
}

impl InitCheck {
    /// Clean when no legacy `AGENTS.local.md`, exclude line, workflow binding,
    /// or committed pointer remains.
    pub fn is_clean(&self) -> bool {
        !self.stale
    }
}

impl Barge {
    /// Inspect `repository` without writing anything and return the retirement
    /// notice alongside any leftover legacy `AGENTS.local.md` artifacts.
    pub fn init(&self, repository: &Path) -> Result<InitReport> {
        let check = self.init_check(repository)?;
        Ok(InitReport {
            retired: true,
            notice: RETIRED_NOTICE.to_string(),
            path: check.path,
            removed_file: false,
            removed_exclude: false,
            removed_binding: false,
            stale: check.stale,
            warnings: check.warnings,
        })
    }

    /// Delete a Barge-written `AGENTS.local.md`, its `.git/info/exclude` entry,
    /// and its `workflow` binding for `repository`. Never edits committed files.
    pub fn init_remove(&self, repository: &Path) -> Result<InitReport> {
        self.core.ensure_writable()?;
        let repository = resolve_repo_dir(repository)?;
        let local_file = repository.join(LOCAL_FILE);

        let _lock = self.core.state.lock()?;
        let mut records = bindings::read(&self.core)?;
        let has_binding = records
            .iter()
            .any(|record| binding_matches_repo(record, &repository));

        let removed_file = remove_barge_local_file(&local_file, has_binding)?;

        let common_dir = git_common_dir(&repository)?;
        let removed_exclude = match common_dir.as_deref() {
            Some(common) => remove_exclude_entry(common)?,
            None => false,
        };

        let before_len = records.len();
        records.retain(|record| !binding_matches_repo(record, &repository));
        let removed_binding = records.len() != before_len;
        if removed_binding {
            bindings::write(&self.core, &records)?;
        }

        let committed = committed_text(&repository)?;
        let committed_pointer = has_committed_reference(&committed);
        let mut warnings = Vec::new();
        if committed_pointer {
            warnings.push(committed_warning(&committed));
        }

        Ok(InitReport {
            retired: true,
            notice: RETIRED_NOTICE.to_string(),
            path: local_file,
            removed_file,
            removed_exclude,
            removed_binding,
            stale: committed_pointer,
            warnings,
        })
    }

    /// Read-only check reporting leftover `AGENTS.local.md`, exclude lines,
    /// `workflow` bindings, or committed pointer lines in `AGENTS.md` as stale.
    pub fn init_check(&self, repository: &Path) -> Result<InitCheck> {
        let repository = resolve_repo_dir(repository)?;
        let local_file = repository.join(LOCAL_FILE);
        let local_file_present = match fs::symlink_metadata(&local_file) {
            Ok(_) => true,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => false,
            Err(source) => return Err(Error::io("cannot inspect", &local_file, &source)),
        };
        let exclude_present = match git_common_dir(&repository)? {
            Some(common) => has_exclude_entry(&common)?,
            None => false,
        };
        let binding_present = bindings::read(&self.core)?
            .iter()
            .any(|record| binding_matches_repo(record, &repository));

        let committed = committed_text(&repository)?;
        let committed_pointer_present = has_committed_reference(&committed);
        let mut warnings = Vec::new();
        if local_file_present || exclude_present || binding_present {
            warnings.push(format!(
                "retired {LOCAL_FILE} artifacts remain in {}; run `barge init --remove --path {}`",
                repository.display(),
                repository.display()
            ));
        }
        if committed_pointer_present {
            warnings.push(committed_warning(&committed));
        }
        let stale =
            local_file_present || exclude_present || binding_present || committed_pointer_present;
        Ok(InitCheck {
            path: local_file,
            stale,
            local_file_present,
            exclude_present,
            binding_present,
            committed_pointer_present,
            warnings,
        })
    }
}

pub(crate) fn committed_has_pointer_or_block(repository: &Path) -> Result<bool> {
    let text = committed_text(repository)?;
    Ok(has_committed_reference(&text))
}

fn resolve_repo_dir(repository: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(repository)
        .map_err(|source| Error::io("cannot resolve the repository", repository, &source))?;
    if !canonical.is_dir() {
        return Err(Error::refused(format!(
            "{} is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn binding_matches_repo(record: &BindingRecord, canonical_repo: &Path) -> bool {
    if record.kind != BindingKind::Workflow {
        return false;
    }
    if let BindingTarget::Workflow { repository, .. } = &record.target {
        if repository == canonical_repo {
            return true;
        }
        if let Ok(resolved) = fs::canonicalize(repository) {
            return resolved == canonical_repo;
        }
    }
    record.consumer == canonical_repo.to_string_lossy().as_ref()
}

fn is_barge_written_local_file(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<!-- Generated by `barge init`")
        || trimmed.starts_with("<!-- Generated by barge init")
        || has_legacy_block(text)
}

fn remove_barge_local_file(path: &Path, has_binding: bool) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(Error::io("cannot inspect", path, &source)),
    };
    if metadata.file_type().is_symlink() {
        return Err(Error::refused(format!(
            "{} is a symlink; refusing to remove it",
            path.display()
        )));
    }
    if metadata.is_dir() {
        return Err(Error::refused(format!(
            "{} is a directory, not a Barge-written file",
            path.display()
        )));
    }
    let bytes = fs::read(path).map_err(|source| Error::io("cannot read", path, &source))?;
    let is_owned = match std::str::from_utf8(&bytes) {
        Ok(text) => has_binding || is_barge_written_local_file(text),
        Err(_) => false,
    };
    if !is_owned {
        return Err(Error::refused(format!(
            "{} was not written by barge; refusing to remove it",
            path.display()
        )));
    }
    fs::remove_file(path).map_err(|source| Error::io("cannot remove", path, &source))?;
    Ok(true)
}

fn excludes(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .any(|line| line == EXCLUDE_ENTRY || line == LOCAL_FILE)
}

fn has_exclude_entry(common: &Path) -> Result<bool> {
    let file = common.join("info").join("exclude");
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(Error::io("cannot read", &file, &source)),
    };
    Ok(excludes(&String::from_utf8_lossy(&bytes)))
}

fn remove_exclude_entry(common: &Path) -> Result<bool> {
    let file = common.join("info").join("exclude");
    let bytes = match fs::read(&file) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(Error::io("cannot read", &file, &source)),
    };
    let text = String::from_utf8_lossy(&bytes);
    if !excludes(&text) {
        return Ok(false);
    }
    let had_trailing_newline = text.ends_with('\n');
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            trimmed != EXCLUDE_ENTRY && trimmed != LOCAL_FILE
        })
        .collect();
    let mut updated = kept.join("\n");
    if !updated.is_empty() && had_trailing_newline {
        updated.push('\n');
    }
    publish(&file, updated.as_bytes())?;
    Ok(true)
}

fn has_legacy_block(content: &str) -> bool {
    content
        .lines()
        .map(str::trim)
        .any(|line| line == START_MARKER || line == END_MARKER)
}

fn has_committed_reference(content: &str) -> bool {
    has_legacy_block(content)
        || content
            .lines()
            .any(|line| line == POINTER_LINE || line.contains(LOCAL_FILE))
}

fn committed_warning(content: &str) -> String {
    if has_legacy_block(content) {
        format!(
            "{COMMITTED_FILE} still has a retired {LOCAL_FILE} reference or barge:workflow block; remove it by hand, since barge never edits committed files"
        )
    } else {
        format!(
            "{COMMITTED_FILE} still mentions retired {LOCAL_FILE}; remove that line by hand, since barge never edits committed files"
        )
    }
}

fn committed_text(repository: &Path) -> Result<String> {
    let file = repository.join(COMMITTED_FILE);
    match fs::read(&file) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(source) => Err(Error::io("cannot read", &file, &source)),
    }
}

fn git_common_dir(repository: &Path) -> Result<Option<PathBuf>> {
    if !repository.join(".git").exists() {
        return Ok(None);
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", "--git-common-dir"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|source| Error::io_message(format!("cannot run git: {source}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(Error::io_message(format!(
            "git rev-parse --git-common-dir in {} failed: {stderr}",
            repository.display()
        )));
    }
    let text = String::from_utf8(output.stdout).map_err(|_| {
        Error::unknown_state("git returned a path or other output that is not UTF-8")
    })?;
    let path = PathBuf::from(text.trim_end_matches(['\n', '\r']));
    Ok(Some(if path.is_absolute() {
        path
    } else {
        repository.join(path)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_markers_and_pointer_lines_are_detected() {
        assert!(!has_committed_reference("# Repo\n\nKeep me.\n"));
        assert!(has_committed_reference(POINTER_LINE));
        assert!(has_committed_reference(&format!(
            "{START_MARKER}\nold\n{END_MARKER}\n"
        )));
        assert!(excludes("# git\n/AGENTS.local.md\n"));
        assert!(excludes("AGENTS.local.md\n"));
        assert!(!excludes("/AGENTS.local.md.bak\n"));
    }
}
