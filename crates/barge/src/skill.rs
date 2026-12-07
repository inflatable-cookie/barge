//! Global Barge skill embedded in the binary and installed into
//! `~/.agents/skills/barge/` with a `~/.claude/skills/barge` symlink.
//!
//! Ownership is tracked through `.barge-skill.json` inside the skill folder.
//! Installation refuses any foreign file, directory or symlink; uninstallation
//! removes only files and links Barge wrote; `maintain` refreshes a Barge-owned
//! stale copy without ever installing when absent.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::state::publish;
use crate::{Barge, Extra};

/// Embedded `SKILL.md` content bundled with this build.
pub const SKILL_CONTENT: &str = include_str!("../../../skills/barge/SKILL.md");

/// Directory name under `~/.agents/skills/` and symlink name under `~/.claude/skills/`.
pub const SKILL_NAME: &str = "barge";

/// Filename of the skill document inside the skill directory.
pub const SKILL_FILE_NAME: &str = "SKILL.md";

/// Ownership marker file inside the Barge-owned skill directory.
pub const SKILL_MARKER_NAME: &str = ".barge-skill.json";

/// Schema identifier stored in [`SKILL_MARKER_NAME`].
pub const SKILL_MARKER_SCHEMA: &str = "barge.skill/1";

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SkillMarker {
    schema: String,
    name: String,
    version: String,
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    extra: Extra,
}

/// Current state of the global Barge skill in the home directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillState {
    Current,
    Stale,
    Missing,
    Foreign,
}

impl SkillState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::Foreign => "foreign",
        }
    }
}

/// What `install` or `uninstall` did to the skill files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillAction {
    Installed,
    Updated,
    Unchanged,
    WouldInstall,
    WouldUpdate,
    Uninstalled,
    Absent,
    WouldUninstall,
}

impl SkillAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::WouldInstall => "would_install",
            Self::WouldUpdate => "would_update",
            Self::Uninstalled => "uninstalled",
            Self::Absent => "absent",
            Self::WouldUninstall => "would_uninstall",
        }
    }
}

/// Result of inspecting the installed global skill without modifying files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillCheck {
    pub state: SkillState,
    pub skill_dir: PathBuf,
    pub claude_link: PathBuf,
    pub version: String,
    pub installed_version: Option<String>,
    pub reason: Option<String>,
}

/// Result of `skill install` or `skill uninstall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillReport {
    pub action: SkillAction,
    pub dry_run: bool,
    pub skill_dir: PathBuf,
    pub claude_link: PathBuf,
    pub version: String,
}

struct SkillPaths {
    agents_dir: PathBuf,
    skill_file: PathBuf,
    marker_file: PathBuf,
    claude_link: PathBuf,
}

impl SkillPaths {
    fn for_home(home: &Path) -> Self {
        let agents_dir = home.join(".agents").join("skills").join(SKILL_NAME);
        let skill_file = agents_dir.join(SKILL_FILE_NAME);
        let marker_file = agents_dir.join(SKILL_MARKER_NAME);
        let claude_link = home.join(".claude").join("skills").join(SKILL_NAME);
        Self {
            agents_dir,
            skill_file,
            marker_file,
            claude_link,
        }
    }
}

impl Barge {
    /// Inspect the global Barge skill installation without modifying files.
    pub fn skill_check(&self) -> Result<SkillCheck> {
        let home = self
            .core
            .home()
            .ok_or_else(|| Error::unknown_state("cannot locate home directory: set HOME"))?;
        inspect_skill(&SkillPaths::for_home(&home))
    }

    /// Install or update `~/.agents/skills/barge/` and symlink `~/.claude/skills/barge` to it.
    ///
    /// Refuses to overwrite any foreign file, directory or symlink not owned by Barge.
    pub fn skill_install(&self, dry_run: bool) -> Result<SkillReport> {
        if !dry_run {
            self.core.ensure_writable()?;
        }
        let home = self
            .core
            .home()
            .ok_or_else(|| Error::unknown_state("cannot locate home directory: set HOME"))?;
        let paths = SkillPaths::for_home(&home);
        install_at(&paths, dry_run)
    }

    /// Remove the Barge-owned global skill files and symlink, leaving foreign files untouched.
    pub fn skill_uninstall(&self, dry_run: bool) -> Result<SkillReport> {
        if !dry_run {
            self.core.ensure_writable()?;
        }
        let home = self
            .core
            .home()
            .ok_or_else(|| Error::unknown_state("cannot locate home directory: set HOME"))?;
        let paths = SkillPaths::for_home(&home);
        uninstall_at(&paths, dry_run)
    }

    /// Refresh an already-installed, Barge-owned skill copy during maintenance.
    /// Never installs when missing, and never touches foreign files.
    pub(crate) fn refresh_installed_skill(&self) -> Result<bool> {
        let Some(home) = self.core.home() else {
            return Ok(false);
        };
        let paths = SkillPaths::for_home(&home);
        let check = inspect_skill(&paths)?;
        if check.state != SkillState::Stale {
            return Ok(false);
        }
        install_at(&paths, false)?;
        Ok(true)
    }
}

fn inspect_skill(paths: &SkillPaths) -> Result<SkillCheck> {
    let dir_state = inspect_agents_dir(paths)?;
    let link_state = inspect_claude_link(paths)?;

    match (&dir_state, &link_state) {
        (DirOwnership::Foreign(reason), _) | (_, LinkOwnership::Foreign(reason)) => {
            Ok(SkillCheck {
                state: SkillState::Foreign,
                skill_dir: paths.agents_dir.clone(),
                claude_link: paths.claude_link.clone(),
                version: VERSION.to_string(),
                installed_version: None,
                reason: Some(reason.clone()),
            })
        }
        (DirOwnership::Missing, LinkOwnership::Missing) => Ok(SkillCheck {
            state: SkillState::Missing,
            skill_dir: paths.agents_dir.clone(),
            claude_link: paths.claude_link.clone(),
            version: VERSION.to_string(),
            installed_version: None,
            reason: Some("global barge skill is not installed".to_string()),
        }),
        (DirOwnership::Missing, LinkOwnership::Owned) => Ok(SkillCheck {
            state: SkillState::Stale,
            skill_dir: paths.agents_dir.clone(),
            claude_link: paths.claude_link.clone(),
            version: VERSION.to_string(),
            installed_version: None,
            reason: Some("skill directory is missing while Claude symlink remains".to_string()),
        }),
        (DirOwnership::Owned { marker, text }, link) => {
            let installed_version = Some(marker.version.clone());
            let mut reasons = Vec::new();
            if text.as_deref() != Some(SKILL_CONTENT) {
                reasons.push("installed SKILL.md differs from this build".to_string());
            }
            if marker.version != VERSION {
                reasons.push(format!(
                    "installed version {} differs from {VERSION}",
                    marker.version
                ));
            }
            if *link == LinkOwnership::Missing {
                reasons.push(format!(
                    "Claude symlink at {} is missing",
                    paths.claude_link.display()
                ));
            }
            let state = if reasons.is_empty() {
                SkillState::Current
            } else {
                SkillState::Stale
            };
            Ok(SkillCheck {
                state,
                skill_dir: paths.agents_dir.clone(),
                claude_link: paths.claude_link.clone(),
                version: VERSION.to_string(),
                installed_version,
                reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
            })
        }
    }
}

fn install_at(paths: &SkillPaths, dry_run: bool) -> Result<SkillReport> {
    let check = inspect_skill(paths)?;
    let action = match check.state {
        SkillState::Foreign => {
            return Err(Error::refused(
                check
                    .reason
                    .unwrap_or_else(|| "skill path is not owned by barge".to_string()),
            ));
        }
        SkillState::Current => SkillAction::Unchanged,
        SkillState::Missing => {
            if dry_run {
                SkillAction::WouldInstall
            } else {
                write_skill_files(paths)?;
                SkillAction::Installed
            }
        }
        SkillState::Stale => {
            if dry_run {
                SkillAction::WouldUpdate
            } else {
                write_skill_files(paths)?;
                SkillAction::Updated
            }
        }
    };
    Ok(SkillReport {
        action,
        dry_run,
        skill_dir: paths.agents_dir.clone(),
        claude_link: paths.claude_link.clone(),
        version: VERSION.to_string(),
    })
}

fn write_skill_files(paths: &SkillPaths) -> Result<()> {
    fs::create_dir_all(&paths.agents_dir)
        .map_err(|source| Error::io("cannot create skill directory", &paths.agents_dir, &source))?;
    publish(&paths.skill_file, SKILL_CONTENT.as_bytes())?;
    let existing_marker = read_owned_marker(&paths.marker_file).ok().flatten();
    let mut marker = SkillMarker {
        schema: SKILL_MARKER_SCHEMA.to_string(),
        name: SKILL_NAME.to_string(),
        version: VERSION.to_string(),
        extra: Extra::new(),
    };
    if let Some(old) = existing_marker {
        marker.extra = old.extra;
    }
    let marker_bytes = serde_json::to_vec_pretty(&marker)
        .map_err(|source| Error::unknown_state(format!("cannot encode skill marker: {source}")))?;
    publish(&paths.marker_file, &marker_bytes)?;

    if fs::symlink_metadata(&paths.claude_link).is_err() {
        if let Some(parent) = paths.claude_link.parent() {
            fs::create_dir_all(parent).map_err(|source| {
                Error::io("cannot create Claude skills directory", parent, &source)
            })?;
        }
        symlink(&paths.agents_dir, &paths.claude_link).map_err(|source| {
            Error::io(
                "cannot create Claude skill symlink",
                &paths.claude_link,
                &source,
            )
        })?;
    }
    Ok(())
}

fn uninstall_at(paths: &SkillPaths, dry_run: bool) -> Result<SkillReport> {
    let dir_owned = matches!(inspect_agents_dir(paths)?, DirOwnership::Owned { .. });
    let link_owned = inspect_claude_link(paths)? == LinkOwnership::Owned;

    if !dir_owned && !link_owned {
        return Ok(SkillReport {
            action: SkillAction::Absent,
            dry_run,
            skill_dir: paths.agents_dir.clone(),
            claude_link: paths.claude_link.clone(),
            version: VERSION.to_string(),
        });
    }

    if dry_run {
        return Ok(SkillReport {
            action: SkillAction::WouldUninstall,
            dry_run: true,
            skill_dir: paths.agents_dir.clone(),
            claude_link: paths.claude_link.clone(),
            version: VERSION.to_string(),
        });
    }

    if link_owned {
        fs::remove_file(&paths.claude_link).map_err(|source| {
            Error::io(
                "cannot remove Claude skill symlink",
                &paths.claude_link,
                &source,
            )
        })?;
    }
    if dir_owned {
        if let Ok(meta) = fs::symlink_metadata(&paths.skill_file) {
            if meta.is_file() && !meta.file_type().is_symlink() {
                fs::remove_file(&paths.skill_file)
                    .map_err(|source| Error::io("cannot remove", &paths.skill_file, &source))?;
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&paths.marker_file) {
            if meta.is_file() && !meta.file_type().is_symlink() {
                fs::remove_file(&paths.marker_file)
                    .map_err(|source| Error::io("cannot remove", &paths.marker_file, &source))?;
            }
        }
        // Only removes the directory when empty, keeping any foreign files untouched.
        let _ = fs::remove_dir(&paths.agents_dir);
    }

    Ok(SkillReport {
        action: SkillAction::Uninstalled,
        dry_run: false,
        skill_dir: paths.agents_dir.clone(),
        claude_link: paths.claude_link.clone(),
        version: VERSION.to_string(),
    })
}

enum DirOwnership {
    Missing,
    Foreign(String),
    Owned {
        marker: SkillMarker,
        text: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkOwnership {
    Missing,
    Owned,
    Foreign(String),
}

fn read_owned_marker(path: &Path) -> Result<Option<SkillMarker>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::io("cannot inspect", path, &source)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Error::refused(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let bytes = fs::read(path).map_err(|source| Error::io("cannot read", path, &source))?;
    let marker: SkillMarker = match serde_json::from_slice(&bytes) {
        Ok(marker) => marker,
        Err(_) => return Ok(None),
    };
    if marker.schema != SKILL_MARKER_SCHEMA || marker.name != SKILL_NAME {
        return Ok(None);
    }
    Ok(Some(marker))
}

fn inspect_agents_dir(paths: &SkillPaths) -> Result<DirOwnership> {
    let meta = match fs::symlink_metadata(&paths.agents_dir) {
        Ok(meta) => meta,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DirOwnership::Missing)
        }
        Err(source) => return Err(Error::io("cannot inspect", &paths.agents_dir, &source)),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(DirOwnership::Foreign(format!(
            "{} exists and is not a skill directory owned by barge",
            paths.agents_dir.display()
        )));
    }
    let marker = match read_owned_marker(&paths.marker_file) {
        Ok(Some(marker)) => marker,
        Ok(None) => {
            return Ok(DirOwnership::Foreign(format!(
                "{} exists without a barge ownership marker ({SKILL_MARKER_NAME})",
                paths.agents_dir.display()
            )));
        }
        Err(error) => return Ok(DirOwnership::Foreign(error.message().to_string())),
    };
    let text = match fs::symlink_metadata(&paths.skill_file) {
        Ok(skill_meta) if skill_meta.file_type().is_symlink() || !skill_meta.is_file() => {
            return Ok(DirOwnership::Foreign(format!(
                "{} is not a regular file",
                paths.skill_file.display()
            )));
        }
        Ok(_) => fs::read_to_string(&paths.skill_file).ok(),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
        Err(source) => return Err(Error::io("cannot read", &paths.skill_file, &source)),
    };
    Ok(DirOwnership::Owned { marker, text })
}

fn inspect_claude_link(paths: &SkillPaths) -> Result<LinkOwnership> {
    let meta = match fs::symlink_metadata(&paths.claude_link) {
        Ok(meta) => meta,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LinkOwnership::Missing)
        }
        Err(source) => return Err(Error::io("cannot inspect", &paths.claude_link, &source)),
    };
    if !meta.file_type().is_symlink() {
        return Ok(LinkOwnership::Foreign(format!(
            "{} exists and is not a symlink owned by barge",
            paths.claude_link.display()
        )));
    }
    let raw_target = fs::read_link(&paths.claude_link)
        .map_err(|source| Error::io("cannot read symlink", &paths.claude_link, &source))?;
    let expected = &paths.agents_dir;
    if raw_target == *expected {
        return Ok(LinkOwnership::Owned);
    }
    let resolved_target = if raw_target.is_absolute() {
        raw_target
    } else if let Some(parent) = paths.claude_link.parent() {
        parent.join(&raw_target)
    } else {
        raw_target
    };
    if let (Ok(canon_link), Ok(canon_dir)) = (
        fs::canonicalize(&resolved_target),
        fs::canonicalize(expected),
    ) {
        if canon_link == canon_dir {
            return Ok(LinkOwnership::Owned);
        }
    }
    Ok(LinkOwnership::Foreign(format!(
        "{} is a symlink pointing elsewhere",
        paths.claude_link.display()
    )))
}
