//! Barge's own scratch: one area per project with an expiry per root, so test
//! runs never scatter folders across a drive root or a home folder.
//!
//! Ordered placement uses separate areas so each volume's roots remain
//! addressable through their own holds and expiry sweeps.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::area::{Absent, Area, AreaRecord, AreaSpec, Eviction, Location};
use crate::error::{Error, ErrorKind, Result};
use crate::root::{read_marker, valid_id, Listing, MarkerRead, Root};
use crate::space::SweepReport;
use crate::state::{validate_name, validate_volume_name};
use crate::{Barge, Core, Extra, Mode, Volume};

/// The namespace every scratch area uses.
pub const NAMESPACE: &str = "scratch";

/// Default lifetime for `barge scratch new` when no `--ttl` is specified (24 hours).
pub const DEFAULT_SCRATCH_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Schema name of the account scratch defaults file (`scratch-defaults.json`).
pub const SCRATCH_DEFAULTS_SCHEMA: &str = "barge.scratch-defaults/1";

/// Account-level defaults for creating expiring scratch roots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_s: Option<u64>,
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: Extra,
}

impl ScratchDefaults {
    /// Empty defaults (uses single-volume resolution and 24-hour TTL).
    pub fn new() -> Self {
        Self {
            schema: Some(SCRATCH_DEFAULTS_SCHEMA.to_string()),
            ..Self::default()
        }
    }

    /// Configured default lifetime, or [`DEFAULT_SCRATCH_TTL`] (24h) when unset.
    pub fn effective_ttl(&self) -> Duration {
        self.ttl_s
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_SCRATCH_TTL)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(volume) = &self.volume {
            validate_volume_name("scratch default volume", volume)?;
        }
        if let Some(fallback) = &self.fallback {
            validate_volume_name("scratch default fallback", fallback)?;
            let Some(volume) = &self.volume else {
                return Err(Error::usage(
                    "scratch default fallback requires a preferred volume",
                ));
            };
            if volume == fallback {
                return Err(Error::usage(
                    "scratch default fallback cannot match the preferred volume",
                ));
            }
        }
        if let Some(ttl_s) = self.ttl_s {
            if ttl_s == 0 {
                return Err(Error::usage(
                    "scratch default ttl must be greater than zero",
                ));
            }
            let ttl = Duration::from_secs(ttl_s);
            u64::try_from(ttl.as_millis())
                .map_err(|_| Error::usage(format!("scratch default ttl {ttl_s}s is too long")))?;
        }
        Ok(())
    }

    pub(crate) fn keep_unknown_from(&mut self, existing: &Self) {
        if self.extra.is_empty() && !existing.extra.is_empty() {
            self.extra = existing.extra.clone();
        }
    }
}

/// Derive a default scratch project name from `cwd`: the git toplevel folder's
/// name when inside a repository, or `cwd`'s folder name outside one.
pub fn default_scratch_project(cwd: &Path) -> Result<String> {
    let target = git_toplevel(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let raw = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            Error::usage(format!(
                "cannot name a scratch project after {}; pass --project",
                target.display()
            ))
        })?;
    let project = raw.to_ascii_lowercase();
    validate_name("scratch project", &project)
        .map_err(|error| Error::usage(format!("{}; pass --project", error.message())))?;
    Ok(project)
}

fn git_toplevel(cwd: &Path) -> Option<std::path::PathBuf> {
    if !cwd.is_dir() {
        return None;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let trimmed = text.trim_end_matches(['\n', '\r']);
    (!trimmed.is_empty()).then(|| std::path::PathBuf::from(trimmed))
}

/// One project's scratch area on one volume.
#[derive(Debug, Clone)]
pub struct Scratch {
    area: Area,
}

impl Scratch {
    pub(crate) fn open(core: Core, volume_name: &str, project: &str) -> Result<Self> {
        validate_name("scratch project", project)?;
        let volume = core.volume(volume_name)?;
        if volume.spec().ram.is_some() {
            return Self::open_scoped(core, &volume, project);
        }
        let placement = core
            .account_layout()?
            .classes
            .get(&crate::Class::Scratch)
            .cloned();
        let mut spec = AreaSpec::new(NAMESPACE, project, volume_name);
        if let Some(placement) = placement {
            if placement.volume != volume_name {
                return Err(Error::refused(format!(
                    "scratch is placed on {}, not {volume_name}",
                    placement.volume
                )));
            }
            let absent = match placement.absent {
                Absent::Fail => Absent::Fail,
                Absent::Fallback { path } => Absent::Fallback {
                    path: path.join(project),
                },
            };
            if placement.path != NAMESPACE {
                spec = spec.folder(format!("{}/{}", placement.path, project));
            }
            spec = spec.absent(absent);
        } else {
            spec = spec.absent(Absent::Fail);
        }
        let proposed = spec.counts_toward_reserve(true).into_record();
        Ok(Self {
            area: core.declare_area(proposed)?,
        })
    }

    fn open_scoped(core: Core, volume: &Volume, project: &str) -> Result<Self> {
        let spec = AreaSpec::new(scoped_namespace(volume), project, volume.name())
            .folder(scoped_folder(volume, project))
            .counts_toward_reserve(volume.spec().ram.is_none());
        Ok(Self {
            area: core.declare_area(spec.into_record())?,
        })
    }

    /// The scratch area behind this project.
    pub fn area(&self) -> &Area {
        &self.area
    }

    /// Where new scratch roots go, or why there is nowhere.
    pub fn location(&self) -> Result<Location> {
        self.area.location()
    }

    /// Create a scratch root that expires after `ttl`.
    pub fn create(&self, label: &str, ttl: Duration) -> Result<Root> {
        crate::root::validate_label(label)?;
        expiry(self.area.now_unix_ms(), ttl)?;
        let volume = self.area.volume();
        if volume.spec().ram.is_some() {
            volume.ensure_ram_mounted()?;
            let _lock = volume.ram_lock(Mode::Shared)?;
            let _mount = volume.open_mount()?;
            check_ram_space(volume)?;
            return self.create_expiring(label, ttl);
        }
        self.create_expiring(label, ttl)
    }

    fn create_expiring(&self, label: &str, ttl: Duration) -> Result<Root> {
        let expires = expiry(self.area.now_unix_ms(), ttl)?;
        self.area.create_root_with_expiry(label, Some(expires))
    }

    /// Every root in this project's scratch area.
    pub fn roots(&self) -> Result<Listing> {
        self.area.list_without_bytes()
    }

    /// Evict expired, idle, unpinned scratch roots.
    pub fn sweep(&self) -> Result<SweepReport> {
        self.area.sweep_expired()
    }
}

impl Barge {
    /// Read the account's scratch defaults (`scratch-defaults.json`), or `None` when unset.
    pub fn scratch_defaults(&self) -> Result<Option<ScratchDefaults>> {
        self.core.state.read_scratch_defaults()
    }

    /// Save account scratch defaults (`scratch-defaults.json`), verifying any named volumes exist.
    pub fn set_scratch_defaults(&self, defaults: ScratchDefaults) -> Result<ScratchDefaults> {
        self.core.ensure_writable()?;
        defaults.validate()?;
        if let Some(volume) = &defaults.volume {
            self.core.volume(volume)?;
        }
        if let Some(fallback) = &defaults.fallback {
            self.core.volume(fallback)?;
        }
        let _lock = self.core.state.lock()?;
        self.core.state.write_scratch_defaults(&defaults)?;
        Ok(self.core.state.read_scratch_defaults()?.unwrap_or(defaults))
    }

    /// Create a scratch root using account defaults (`volume`, `fallback`, `ttl_s`),
    /// falling back to the single registered scratch-capable volume when no defaults are set.
    pub fn scratch_default(
        &self,
        project: &str,
        label: &str,
        ttl: Option<Duration>,
    ) -> Result<(Scratch, Root)> {
        self.scratch_new(None, None, Some(project), label, ttl, None)
    }

    /// Create a scratch root with optional overrides for `volume`, `fallback`,
    /// `project`, and `ttl`, resolving omitted arguments from account scratch
    /// defaults, the single-volume rule, and git/cwd project inference.
    pub fn scratch_new(
        &self,
        volume: Option<&str>,
        fallback: Option<&str>,
        project: Option<&str>,
        label: &str,
        ttl: Option<Duration>,
        cwd: Option<&Path>,
    ) -> Result<(Scratch, Root)> {
        self.core.ensure_writable()?;
        let project = match project {
            Some(project) => {
                validate_name("scratch project", project)?;
                project.to_string()
            }
            None => {
                let dir = match cwd {
                    Some(dir) => dir.to_path_buf(),
                    None => std::env::current_dir().map_err(|source| {
                        Error::io_message(format!("cannot read the current directory: {source}"))
                    })?,
                };
                default_scratch_project(&dir)?
            }
        };
        crate::root::validate_label(label)?;
        let defaults = self.scratch_defaults()?;
        let effective_ttl = ttl.unwrap_or_else(|| {
            defaults
                .as_ref()
                .map_or(DEFAULT_SCRATCH_TTL, ScratchDefaults::effective_ttl)
        });
        expiry(self.core.clock.now_unix_ms(), effective_ttl)?;

        let (selected_volume, selected_fallback) = match (volume, fallback) {
            (Some(vol), fb) => {
                validate_volume_name("scratch volume", vol)?;
                if let Some(fb) = fb {
                    validate_volume_name("scratch fallback", fb)?;
                    if vol == fb {
                        return Err(Error::usage(
                            "scratch fallback cannot match the preferred volume",
                        ));
                    }
                }
                (vol.to_string(), fb.map(str::to_string))
            }
            (None, Some(fb)) => {
                validate_volume_name("scratch fallback", fb)?;
                let default_vol = defaults
                    .as_ref()
                    .and_then(|d| d.volume.clone())
                    .ok_or_else(|| {
                        Error::usage("--fallback requires --volume or configured scratch defaults")
                    })?;
                if default_vol == fb {
                    return Err(Error::usage(
                        "scratch fallback cannot match the preferred volume",
                    ));
                }
                (default_vol, Some(fb.to_string()))
            }
            (None, None) => {
                if let Some(vol) = defaults.as_ref().and_then(|d| d.volume.clone()) {
                    let fb = defaults.as_ref().and_then(|d| d.fallback.clone());
                    (vol, fb)
                } else {
                    let volumes = self.volumes()?;
                    if volumes.len() == 1 {
                        (volumes[0].name().to_string(), None)
                    } else {
                        return Err(Error::refused(
                            "no scratch defaults set; configure with `barge scratch defaults --volume <V> [--fallback <F>]`",
                        ));
                    }
                }
            }
        };

        if let Some(fb) = selected_fallback.as_deref() {
            return self.scratch_preferred(&[&selected_volume, fb], &project, label, effective_ttl);
        }
        let layout_matches = self
            .layout()?
            .classes
            .get(&crate::Class::Scratch)
            .is_none_or(|placement| placement.volume == selected_volume);
        if layout_matches {
            let scratch = self.scratch(&selected_volume, &project)?;
            let root = scratch.create(label, effective_ttl)?;
            Ok((scratch, root))
        } else {
            self.create_preferred_on(&selected_volume, &project, label, effective_ttl)
        }
    }

    /// Create scratch on the first available registered volume, in order.
    /// Each candidate uses its own area. This request only uses volume-backed
    /// paths and never resolves an area's host-path fallback.
    pub fn scratch_preferred(
        &self,
        volumes: &[&str],
        project: &str,
        label: &str,
        ttl: Duration,
    ) -> Result<(Scratch, Root)> {
        self.core.ensure_writable()?;
        validate_name("scratch project", project)?;
        crate::root::validate_label(label)?;
        expiry(self.core.clock.now_unix_ms(), ttl)?;
        if volumes.is_empty() {
            return Err(Error::usage("scratch needs at least one preferred volume"));
        }
        for name in volumes {
            validate_volume_name("scratch volume", name)?;
        }
        let mut reasons = Vec::new();
        for name in volumes {
            match self.create_preferred_on(name, project, label, ttl) {
                Ok(created) => return Ok(created),
                Err(error)
                    if matches!(error.kind(), ErrorKind::Usage | ErrorKind::UnknownState) =>
                {
                    return Err(error);
                }
                Err(error) => reasons.push(format!("{name}: {error}")),
            }
        }
        Err(Error::refused(format!(
            "no preferred scratch volume is usable ({})",
            reasons.join("; ")
        )))
    }

    fn create_preferred_on(
        &self,
        name: &str,
        project: &str,
        label: &str,
        ttl: Duration,
    ) -> Result<(Scratch, Root)> {
        let volume = self.volume(name)?;
        volume.ensure_ram_mounted()?;
        let _lock = volume.ram_lock(Mode::Shared)?;
        let _mount = volume.open_mount()?;
        if volume.spec().ram.is_some() {
            check_ram_space(&volume)?;
        }
        let scratch = Scratch::open_scoped(self.core.clone(), &volume, project)?;
        let root = scratch.create_expiring(label, ttl)?;
        Ok((scratch, root))
    }

    /// Evict a finished scratch root identified by its directory path or root ID.
    ///
    /// Respects cooperative holds and pins via [`Area::evict`], and refuses to
    /// touch symlinks or roots outside Barge's scratch areas.
    pub fn scratch_done(
        &self,
        target: &str,
        volume: Option<&str>,
        project: Option<&str>,
    ) -> Result<Eviction> {
        self.core.ensure_writable()?;
        if let Some(volume) = volume {
            validate_volume_name("volume", volume)?;
        }
        if let Some(project) = project {
            validate_name("scratch project", project)?;
        }
        let trimmed = target.trim_end_matches('/');
        let target = if trimmed.is_empty() { target } else { trimmed };
        if target.is_empty() {
            return Err(Error::usage("scratch done needs <path|id>"));
        }
        let is_explicit_path = target.contains('/')
            || target.contains('\\')
            || target == "."
            || target == ".."
            || target.starts_with('.');
        if !is_explicit_path && valid_id(target) {
            match self.scratch_done_by_id(target, volume, project) {
                Ok(eviction) => return Ok(eviction),
                Err(error)
                    if error.kind() == ErrorKind::NotFound
                        && fs::symlink_metadata(target).is_ok() => {}
                Err(error) => return Err(error),
            }
        }
        self.scratch_done_by_path(Path::new(target), volume, project)
    }

    fn scratch_done_by_id(
        &self,
        id: &str,
        volume: Option<&str>,
        project: Option<&str>,
    ) -> Result<Eviction> {
        let mut matches = Vec::new();
        for area in self.areas()? {
            if !is_scratch(&area) {
                continue;
            }
            if volume.is_some_and(|name| area.record().volume != name) {
                continue;
            }
            if project.is_some_and(|name| area.record().name != name) {
                continue;
            }
            if area.resolve(id).is_ok() {
                matches.push(area);
            }
        }
        match matches.len() {
            0 => Err(Error::not_found(format!("no scratch root with id {id}"))),
            1 => matches.swap_remove(0).evict(id),
            _ => Err(Error::refused(format!(
                "multiple scratch roots match id {id}; pass the path or --volume/--project"
            ))),
        }
    }

    fn scratch_done_by_path(
        &self,
        path: &Path,
        volume: Option<&str>,
        project: Option<&str>,
    ) -> Result<Eviction> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::not_found(format!(
                    "no scratch root at {}",
                    path.display()
                )));
            }
            Err(source) => return Err(Error::io("cannot inspect", path, &source)),
        };
        if metadata.file_type().is_symlink() {
            return Err(Error::refused(format!(
                "{} is a symlink, not a scratch root",
                path.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(Error::refused(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        let marker = match read_marker(path) {
            MarkerRead::Valid(marker) => marker,
            MarkerRead::Missing => {
                return Err(Error::refused(format!(
                    "{} is not a Barge scratch root (no {})",
                    path.display(),
                    crate::root::MARKER_NAME
                )));
            }
            MarkerRead::Invalid(reason) => {
                return Err(Error::refused(format!(
                    "{} is not a valid Barge scratch root: {reason}",
                    path.display()
                )));
            }
        };
        let area = self.find_area(&marker.area)?;
        if !is_scratch(&area) {
            return Err(Error::refused(format!(
                "{} belongs to {}, which is not a scratch area",
                path.display(),
                marker.area
            )));
        }
        if volume.is_some_and(|name| area.record().volume != name) {
            return Err(Error::not_found(format!(
                "no scratch root at {} on volume {}",
                path.display(),
                volume.unwrap_or_default()
            )));
        }
        if project.is_some_and(|name| area.record().name != name) {
            return Err(Error::not_found(format!(
                "no scratch root at {} for project {}",
                path.display(),
                project.unwrap_or_default()
            )));
        }
        let canon_target =
            fs::canonicalize(path).map_err(|source| Error::io("cannot resolve", path, &source))?;
        let folder = crate::root::marker_folder(&marker);
        let matches_area_dir = area.search_dirs()?.into_iter().any(|(dir, _)| {
            fs::canonicalize(&dir)
                .map(|canon_dir| canon_dir.join(&folder) == canon_target)
                .unwrap_or(false)
        });
        if !matches_area_dir {
            return Err(Error::refused(format!(
                "{} is not inside scratch area {}",
                path.display(),
                area.key().label()
            )));
        }
        area.evict(&marker.id)
    }
}

fn expiry(now: u64, ttl: Duration) -> Result<u64> {
    let millis = u64::try_from(ttl.as_millis())
        .map_err(|_| Error::usage(format!("scratch lifetime {ttl:?} is too long")))?;
    now.checked_add(millis)
        .ok_or_else(|| Error::usage(format!("scratch lifetime {ttl:?} overflows the clock")))
}

fn check_ram_space(volume: &Volume) -> Result<()> {
    let barge = Barge {
        core: volume.core.clone(),
    };
    barge.sweep_scratch(volume.name(), None)?;
    let free = volume.free_bytes()?;
    let reserve = volume.spec().reserve_bytes;
    if free < reserve {
        return Err(Error::refused(format!(
            "RAM volume {} has {free} bytes free, below its {reserve}-byte reserve",
            volume.name(),
        )));
    }
    Ok(())
}

fn scoped_namespace(volume: &Volume) -> String {
    let identity = volume
        .spec()
        .uuid
        .to_ascii_lowercase()
        .replace('-', "")
        .replace(":subvol=", "-");
    format!("{NAMESPACE}-{identity}")
}

fn scoped_folder(volume: &Volume, project: &str) -> String {
    if volume.spec().ram.is_some() {
        format!("{NAMESPACE}/{project}")
    } else {
        format!("{NAMESPACE}/.preferred/{project}")
    }
}

pub(crate) fn is_scoped(volume: &Volume, record: &AreaRecord) -> bool {
    record.namespace.starts_with("scratch-") && record.namespace == scoped_namespace(volume)
}

pub(crate) fn is_scratch(area: &Area) -> bool {
    area.record().namespace == NAMESPACE || is_scoped(area.volume(), area.record())
}

pub(crate) fn validate_ram_area(volume: &Volume, record: &AreaRecord) -> Result<()> {
    if volume.spec().ram.is_some()
        && (!is_scoped(volume, record)
            || record.folder.as_deref() != Some(&scoped_folder(volume, &record.name))
            || record.absent != Absent::Fail
            || record.counts_toward_reserve
            || record.soft_cap_bytes.is_some())
    {
        return Err(Error::refused(format!(
            "RAM volume {} only accepts Barge-managed scratch areas",
            volume.name()
        )));
    }
    Ok(())
}
