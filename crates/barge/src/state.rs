//! The account state directory: `volumes.json`, `areas/<namespace>.<area>.json`,
//! one state lock and atomic publication.
//!
//! A read that fails validation is an error, never an empty state: unknown is
//! never safe. A missing `volumes.json` or `areas/` is simply an account that
//! has not registered anything yet.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::area::{AreaKey, AreaRecord, AREA_SCHEMA};
use crate::error::{Error, Result};
use crate::hold::Mode;
use crate::maintain::{
    MaintainConfig, MaintainState, MAINTAIN_CONFIG_SCHEMA, MAINTAIN_STATE_SCHEMA,
};
use crate::scratch::{ScratchDefaults, SCRATCH_DEFAULTS_SCHEMA};
use crate::volume::{VolumeSpec, VOLUMES_SCHEMA};

/// The state lock's file name inside the account state directory.
const LOCK_NAME: &str = "lock";
/// The lock file used to serialize background maintenance runs.
const MAINTAIN_LOCK_NAME: &str = "maintain.lock";
/// The file that lists registered volumes.
const VOLUMES_NAME: &str = "volumes.json";
/// The file that records the last maintenance run and resume cursor.
const MAINTAIN_NAME: &str = "maintain.json";
/// The operator config file for maintenance and straggler sweep.
const MAINTAIN_CONFIG_NAME: &str = "maintain-config.json";
/// Account-level scratch defaults (preferred volume, fallback, default TTL).
const SCRATCH_DEFAULTS_NAME: &str = "scratch-defaults.json";
/// The folder holding one file per declared area.
const AREAS_DIR: &str = "areas";

static PUBLISH_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A directory that holds Barge's account state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StateDir {
    root: PathBuf,
}

impl StateDir {
    /// The state directory named by `BARGE_STATE_DIR`, or the platform default.
    pub(crate) fn discover() -> Result<PathBuf> {
        if let Some(explicit) = std::env::var_os("BARGE_STATE_DIR") {
            if !explicit.is_empty() {
                return Ok(PathBuf::from(explicit));
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(state_home) = std::env::var_os("XDG_STATE_HOME") {
            if !state_home.is_empty() {
                return Ok(PathBuf::from(state_home).join("barge"));
            }
        }
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                Error::unknown_state(
                    "cannot locate the account state directory: set BARGE_STATE_DIR",
                )
            })?;
        if cfg!(target_os = "macos") {
            Ok(home.join("Library/Application Support/barge"))
        } else {
            Ok(home.join(".local/state/barge"))
        }
    }

    /// Open (creating when needed) an account state directory.
    pub(crate) fn open(root: PathBuf) -> Result<Self> {
        if !root.is_absolute() {
            return Err(Error::usage(format!(
                "state directory {} is not absolute",
                root.display()
            )));
        }
        let state = Self { root };
        fs::create_dir_all(state.areas_dir()).map_err(|source| {
            Error::io(
                "cannot create state directory",
                state.areas_dir().as_path(),
                &source,
            )
        })?;
        Ok(state)
    }

    /// Open an account path for reads without creating it or any child.
    pub(crate) fn open_read_only(root: PathBuf) -> Result<Self> {
        if !root.is_absolute() {
            return Err(Error::usage(format!(
                "state directory {} is not absolute",
                root.display()
            )));
        }
        Ok(Self { root })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    fn volumes_path(&self) -> PathBuf {
        self.root.join(VOLUMES_NAME)
    }

    fn maintain_path(&self) -> PathBuf {
        self.root.join(MAINTAIN_NAME)
    }

    fn maintain_config_path(&self) -> PathBuf {
        self.root.join(MAINTAIN_CONFIG_NAME)
    }

    fn scratch_defaults_path(&self) -> PathBuf {
        self.root.join(SCRATCH_DEFAULTS_NAME)
    }

    fn areas_dir(&self) -> PathBuf {
        self.root.join(AREAS_DIR)
    }

    fn area_path(&self, key: &AreaKey) -> PathBuf {
        self.areas_dir().join(format!("{}.json", key.file_stem()))
    }

    /// Take the account state lock, waiting for another writer.
    pub(crate) fn lock(&self) -> Result<StateLock> {
        StateLock::acquire(&self.root)
    }

    /// Try the same account lock without waiting for another writer.
    pub(crate) fn try_lock(&self) -> Result<Option<StateLock>> {
        let file = StateLock::open(&self.root)?;
        let acquired = crate::os::flock(&file, Mode::Exclusive, false)?;
        Ok(acquired.then_some(StateLock {
            _hold: crate::os::LockHold::new(file),
        }))
    }

    /// Try the maintenance lock without waiting for another run.
    pub(crate) fn try_maintain_lock(&self) -> Result<Option<StateLock>> {
        let file = crate::os::open_lock(
            &self.root.join(MAINTAIN_LOCK_NAME),
            "cannot open the maintenance lock",
        )?;
        let acquired = crate::os::flock(&file, Mode::Exclusive, false)?;
        Ok(acquired.then_some(StateLock {
            _hold: crate::os::LockHold::new(file),
        }))
    }

    /// Whether another process currently holds the maintenance lock. Opens the
    /// lock file read-only and never creates it, so read-only callers are safe.
    pub(crate) fn maintain_locked(&self) -> Result<bool> {
        let path = self.root.join(MAINTAIN_LOCK_NAME);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => {
                return Err(Error::io(
                    "cannot open the maintenance lock",
                    &path,
                    &source,
                ))
            }
        };
        Self::maintain_lock_held(file)
    }

    /// Whether `file`'s maintenance lock is already held, taking it only to
    /// read it. The momentary lock unlocks explicitly on return: a forked
    /// child's copy of this descriptor must not keep the lock held after the
    /// probe returns and refuse the next maintenance start spuriously.
    fn maintain_lock_held(file: File) -> Result<bool> {
        let hold = crate::os::LockHold::new(file);
        Ok(!crate::os::flock(hold.file(), Mode::Exclusive, false)?)
    }

    /// Read `maintain.json`. A missing file means maintenance has not run yet.
    pub(crate) fn read_maintain_state(&self) -> Result<Option<MaintainState>> {
        let path = self.maintain_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(Error::io("cannot read", &path, &source)),
        };
        let state: MaintainState = serde_json::from_slice(&bytes).map_err(|source| {
            Error::unknown_state(format!("cannot parse {}: {source}", path.display()))
        })?;
        if state.schema != MAINTAIN_STATE_SCHEMA {
            return Err(Error::unknown_state(format!(
                "{} has schema {}, not {MAINTAIN_STATE_SCHEMA}",
                path.display(),
                state.schema
            )));
        }
        Ok(Some(state))
    }

    /// Publish `maintain.json` by atomic rename.
    pub(crate) fn write_maintain_state(&self, state: &MaintainState) -> Result<()> {
        let _ = self.write_maintain_state_with(state, |temporary, path| {
            fs::rename(temporary, path).map(|()| true)
        })?;
        Ok(())
    }

    /// Publish `maintain.json` through a caller-supplied atomic commit step.
    /// Returning `Ok(false)` cancels publication and removes the staging file.
    pub(crate) fn write_maintain_state_with(
        &self,
        state: &MaintainState,
        commit: impl FnOnce(&Path, &Path) -> std::io::Result<bool>,
    ) -> Result<bool> {
        if state.schema != MAINTAIN_STATE_SCHEMA {
            return Err(Error::unknown_state(format!(
                "refusing to publish maintain schema {}, not {MAINTAIN_STATE_SCHEMA}",
                state.schema
            )));
        }
        let bytes = serde_json::to_vec_pretty(state).map_err(|source| {
            Error::unknown_state(format!("cannot encode maintain state: {source}"))
        })?;
        publish_with_commit(&self.maintain_path(), &bytes, true, commit)
    }

    /// Read `maintain-config.json`. Missing file returns defaults.
    pub(crate) fn read_maintain_config(&self) -> Result<MaintainConfig> {
        let path = self.maintain_config_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(MaintainConfig::default())
            }
            Err(source) => return Err(Error::io("cannot read", &path, &source)),
        };
        let mut config: MaintainConfig = serde_json::from_slice(&bytes).map_err(|source| {
            Error::unknown_state(format!("cannot parse {}: {source}", path.display()))
        })?;
        if let Some(schema) = config.schema.as_deref() {
            if schema != MAINTAIN_CONFIG_SCHEMA {
                return Err(Error::unknown_state(format!(
                    "{} has schema {schema}, not {MAINTAIN_CONFIG_SCHEMA}",
                    path.display()
                )));
            }
        }
        config.normalize_and_validate().map_err(|error| {
            Error::unknown_state(format!("invalid {}: {error}", path.display()))
        })?;
        Ok(config)
    }

    /// Publish `maintain-config.json` by atomic rename.
    pub(crate) fn write_maintain_config(&self, config: &MaintainConfig) -> Result<()> {
        let mut normalized = config.clone();
        if let Some(schema) = normalized.schema.as_deref() {
            if schema != MAINTAIN_CONFIG_SCHEMA {
                return Err(Error::unknown_state(format!(
                    "refusing to publish maintain config schema {schema}, not {MAINTAIN_CONFIG_SCHEMA}"
                )));
            }
        } else {
            normalized.schema = Some(MAINTAIN_CONFIG_SCHEMA.to_string());
        }
        normalized.normalize_and_validate()?;
        let bytes = serde_json::to_vec_pretty(&normalized).map_err(|source| {
            Error::unknown_state(format!("cannot encode maintain config: {source}"))
        })?;
        publish(&self.maintain_config_path(), &bytes)
    }

    /// Read `scratch-defaults.json`. A missing file means defaults are not yet configured.
    pub(crate) fn read_scratch_defaults(&self) -> Result<Option<ScratchDefaults>> {
        let path = self.scratch_defaults_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(Error::io("cannot read", &path, &source)),
        };
        let defaults: ScratchDefaults = serde_json::from_slice(&bytes).map_err(|source| {
            Error::unknown_state(format!("cannot parse {}: {source}", path.display()))
        })?;
        if let Some(schema) = defaults.schema.as_deref() {
            if schema != SCRATCH_DEFAULTS_SCHEMA {
                return Err(Error::unknown_state(format!(
                    "{} has schema {schema}, not {SCRATCH_DEFAULTS_SCHEMA}",
                    path.display()
                )));
            }
        }
        defaults.validate().map_err(|error| {
            Error::unknown_state(format!("invalid {}: {error}", path.display()))
        })?;
        Ok(Some(defaults))
    }

    /// Publish `scratch-defaults.json` by atomic rename, preserving unknown fields.
    pub(crate) fn write_scratch_defaults(&self, defaults: &ScratchDefaults) -> Result<()> {
        let mut normalized = defaults.clone();
        if let Some(schema) = normalized.schema.as_deref() {
            if schema != SCRATCH_DEFAULTS_SCHEMA {
                return Err(Error::unknown_state(format!(
                    "refusing to publish scratch defaults schema {schema}, not {SCRATCH_DEFAULTS_SCHEMA}"
                )));
            }
        } else {
            normalized.schema = Some(SCRATCH_DEFAULTS_SCHEMA.to_string());
        }
        normalized.validate()?;
        if let Some(existing) = self.read_scratch_defaults()? {
            normalized.keep_unknown_from(&existing);
        }
        let bytes = serde_json::to_vec_pretty(&normalized).map_err(|source| {
            Error::unknown_state(format!("cannot encode scratch defaults: {source}"))
        })?;
        publish(&self.scratch_defaults_path(), &bytes)
    }

    /// Take the account lock for a snapshot without creating any files.
    pub(crate) fn read_lock(&self) -> Result<StateLock> {
        let path = self.root.join(LOCK_NAME);
        let file = File::open(&path)
            .map_err(|error| Error::io("cannot open the state lock", &path, &error))?;
        crate::os::flock(&file, Mode::Shared, true)?;
        Ok(StateLock {
            _hold: crate::os::LockHold::new(file),
        })
    }

    /// Read `volumes.json`. A missing file is an empty account.
    pub(crate) fn read_volumes(&self) -> Result<Vec<VolumeSpec>> {
        let Some(document) = self.read_volumes_document()? else {
            return Ok(Vec::new());
        };
        if document.schema != VOLUMES_SCHEMA {
            return Err(Error::unknown_state(format!(
                "{} has schema {}, not {VOLUMES_SCHEMA}",
                self.volumes_path().display(),
                document.schema
            )));
        }
        let mut volumes = Vec::new();
        for raw in &document.volumes {
            let parsed = serde_json::from_str::<VolumeSpec>(raw.get())
                .map_err(|error| error.to_string())
                .and_then(|spec| {
                    spec.validate()
                        .map(|()| spec)
                        .map_err(|error| error.to_string())
                });
            match parsed {
                Ok(spec) => volumes.push(spec),
                Err(error) => eprintln!(
                    "barge: skipping invalid volume in {}: {error}",
                    self.volumes_path().display()
                ),
            }
        }
        Ok(volumes)
    }

    /// Read the stored `volumes.json` document, including the fields this build
    /// does not know, so a write can put them back.
    fn read_volumes_document(&self) -> Result<Option<VolumesDocument>> {
        let path = self.volumes_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(Error::io("cannot read", &path, &source)),
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|source| {
            Error::unknown_state(format!("cannot parse {}: {source}", path.display()))
        })
    }

    /// Publish `volumes.json` by atomic rename.
    ///
    /// The document keeps the fields this build did not understand when it read
    /// the file, so a consumer pinned to an older Barge never drops data a newer
    /// one wrote.
    pub(crate) fn write_volumes(&self, volumes: &[VolumeSpec]) -> Result<()> {
        let existing = self.read_volumes_document()?;
        let mut entries = Vec::new();
        if let Some(document) = &existing {
            if document.schema != VOLUMES_SCHEMA {
                return Err(Error::unknown_state(format!(
                    "unknown volumes schema {}",
                    document.schema
                )));
            }
            for raw in &document.volumes {
                let valid = serde_json::from_str::<VolumeSpec>(raw.get())
                    .ok()
                    .is_some_and(|spec| spec.validate().is_ok());
                if !valid {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw.get()) {
                        if let Some(name) = value.get("name").and_then(|name| name.as_str()) {
                            if volumes.iter().any(|volume| volume.name == name) {
                                return Err(Error::unknown_state(format!(
                                    "cannot replace invalid volume {name}"
                                )));
                            }
                        }
                    }
                    entries.push(raw.clone());
                }
            }
        }
        for volume in volumes {
            entries.push(serde_json::value::to_raw_value(volume).map_err(|source| {
                Error::unknown_state(format!("cannot encode volume: {source}"))
            })?);
        }
        let document = VolumesDocument {
            schema: VOLUMES_SCHEMA.to_string(),
            volumes: entries,
            extra: existing.map(|document| document.extra).unwrap_or_default(),
        };
        let bytes = serde_json::to_vec_pretty(&document)
            .map_err(|source| Error::unknown_state(format!("cannot encode volumes: {source}")))?;
        publish(&self.volumes_path(), &bytes)
    }

    /// Read one area declaration, `None` when it was never declared.
    pub(crate) fn read_area(&self, key: &AreaKey) -> Result<Option<AreaRecord>> {
        let path = self.area_path(key);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(Error::io("cannot read", &path, &source)),
        };
        let record: AreaRecord = serde_json::from_slice(&bytes).map_err(|source| {
            Error::unknown_state(format!("cannot parse {}: {source}", path.display()))
        })?;
        record
            .validate()
            .map_err(|e| Error::unknown_state(format!("invalid {}: {e}", path.display())))?;
        if record.key() != *key {
            return Err(Error::unknown_state(format!(
                "{} declares area {}, not {}",
                path.display(),
                record.key().label(),
                key.label()
            )));
        }
        Ok(Some(record))
    }

    /// Read every area declaration in the account.
    pub(crate) fn read_areas(&self) -> Result<Vec<AreaRecord>> {
        let dir = self.areas_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(Error::io("cannot list", &dir, &source)),
        };
        let mut records = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| Error::io("cannot list", &dir, &source))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let bytes =
                fs::read(&path).map_err(|source| Error::io("cannot read", &path, &source))?;
            let record: AreaRecord = serde_json::from_slice(&bytes).map_err(|source| {
                Error::unknown_state(format!("cannot parse {}: {source}", path.display()))
            })?;
            record
                .validate()
                .map_err(|e| Error::unknown_state(format!("invalid {}: {e}", path.display())))?;
            if path != self.area_path(&record.key()) {
                return Err(Error::unknown_state(format!(
                    "{} declares area {}, but its file name differs",
                    path.display(),
                    record.key().label()
                )));
            }
            records.push(record);
        }
        Ok(records)
    }

    /// Publish one area declaration by atomic rename.
    pub(crate) fn write_area(&self, record: &AreaRecord) -> Result<()> {
        record.validate()?;
        if record.schema != AREA_SCHEMA {
            return Err(Error::unknown_state(format!(
                "refusing to publish area schema {}, not {AREA_SCHEMA}",
                record.schema
            )));
        }
        let bytes = serde_json::to_vec_pretty(record)
            .map_err(|source| Error::unknown_state(format!("cannot encode area: {source}")))?;
        publish(&self.area_path(&record.key()), &bytes)
    }

    /// Forget one area declaration. A file already gone is already forgotten.
    pub(crate) fn remove_area(&self, key: &AreaKey) -> Result<()> {
        let path = self.area_path(key);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(Error::io("cannot remove", &path, &source)),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct VolumesDocument {
    schema: String,
    volumes: Vec<Box<serde_json::value::RawValue>>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    extra: crate::Extra,
}

/// The held account state lock (also the maintenance lock). Dropping it
/// releases the lock explicitly, so a descriptor a parallel thread's fork
/// inherited cannot keep it past the release; see [`LockHold`](crate::os::LockHold).
#[derive(Debug)]
pub(crate) struct StateLock {
    /// Held only for the lock it carries; dropping it releases the lock, so
    /// the value is never read.
    _hold: crate::os::LockHold,
}

impl StateLock {
    fn acquire(root: &Path) -> Result<Self> {
        let file = Self::open(root)?;
        crate::os::flock(&file, Mode::Exclusive, true)?;
        Ok(Self {
            _hold: crate::os::LockHold::new(file),
        })
    }

    fn open(root: &Path) -> Result<File> {
        crate::os::open_lock(&root.join(LOCK_NAME), "cannot open the state lock")
    }
}

/// Write `bytes` to `path` through a temporary file in the same directory and an
/// atomic rename, so a reader sees the old document or the new one, never half.
pub(crate) fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    publish_with_durability(path, bytes, true)
}

/// Atomically replace advisory state without flushing it to stable storage.
pub(crate) fn publish_advisory(path: &Path, bytes: &[u8]) -> Result<()> {
    publish_with_durability(path, bytes, false)
}

fn publish_with_durability(path: &Path, bytes: &[u8], durable: bool) -> Result<()> {
    let _ = publish_with_commit(path, bytes, durable, |temporary, path| {
        fs::rename(temporary, path).map(|()| true)
    })?;
    Ok(())
}

fn publish_with_commit(
    path: &Path,
    bytes: &[u8],
    durable: bool,
    commit: impl FnOnce(&Path, &Path) -> std::io::Result<bool>,
) -> Result<bool> {
    let directory = path.parent().ok_or_else(|| {
        Error::unknown_state(format!("{} has no parent directory", path.display()))
    })?;
    fs::create_dir_all(directory)
        .map_err(|source| Error::io("cannot create", directory, &source))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("document");
    let temporary = directory.join(format!(".{name}.{}.tmp", unique_suffix()));
    let write = (|| -> std::io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(bytes)?;
        if durable {
            file.sync_all()?;
            #[cfg(test)]
            SYNC_COUNTS.with(|counts| counts.set((counts.get().0 + 1, counts.get().1)));
        }
        Ok(())
    })();
    if let Err(source) = write {
        let _ = fs::remove_file(&temporary);
        return Err(Error::io("cannot write", &temporary, &source));
    }
    #[cfg(test)]
    BEFORE_RENAME.with(|hook| {
        if let Some(callback) = hook.borrow_mut().take() {
            callback();
        }
    });
    match commit(&temporary, path) {
        Ok(true) => {}
        Ok(false) => {
            let _ = fs::remove_file(&temporary);
            return Ok(false);
        }
        Err(source) => {
            let _ = fs::remove_file(&temporary);
            return Err(Error::io("cannot publish", path, &source));
        }
    }
    // Best effort: make the rename durable without making it a failure.
    if durable {
        if let Ok(directory) = File::open(directory) {
            let _ = directory.sync_all();
            #[cfg(test)]
            SYNC_COUNTS.with(|counts| counts.set((counts.get().0, counts.get().1 + 1)));
        }
    }
    Ok(true)
}

#[cfg(test)]
thread_local! {
    static BEFORE_RENAME: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static SYNC_COUNTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
pub(crate) fn set_before_rename(hook: Option<Box<dyn FnOnce()>>) {
    BEFORE_RENAME.with(|slot| *slot.borrow_mut() = hook);
}

fn unique_suffix() -> String {
    let counter = PUBLISH_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{}.{counter}", std::process::id())
}

/// Validate an account identifier: a lowercase name safe in a file name.
pub fn validate_name(field: &str, value: &str) -> Result<()> {
    let mut bytes = value.bytes();
    let first = bytes.next();
    let valid_first = first.is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let valid_rest = bytes.all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
    });
    if !valid_first || !valid_rest || value.len() > 64 || value == "." || value == ".." {
        return Err(Error::usage(format!(
            "{field} {value:?} must be 1-64 characters of lowercase letters, digits, '-', '_' or '.'"
        )));
    }
    Ok(())
}

/// Validate a volume's display name: letters, digits, '-', '_' and '.'.
///
/// A volume name is a label, not a folder: it may carry capitals ("Builds") and
/// never reaches a path.
pub fn validate_volume_name(field: &str, value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('.')
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        return Err(Error::usage(format!(
            "{field} {value:?} must be 1-64 letters, digits, '-', '_' or '.'"
        )));
    }
    Ok(())
}

/// Validate a relative folder path: slash-separated, no `..`, no absolute path.
pub fn validate_relative_path(field: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Ok(());
    }
    for component in value.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.contains('\0')
            || component.contains('\\')
        {
            return Err(Error::usage(format!(
                "{field} {value:?} must be a relative folder path without '.', '..' or empty components"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;

    #[test]
    fn advisory_replacement_keeps_old_document_until_rename() {
        let temp = crate::testing::TempDir::new("atomic-publish").unwrap();
        let path = temp.child("activity.json");
        std::fs::write(&path, b"old document").unwrap();
        let reader_path = path.clone();
        super::BEFORE_RENAME.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                assert_eq!(std::fs::read(reader_path).unwrap(), b"old document");
            }));
        });
        super::publish_advisory(&path, b"new document").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new document");
    }

    #[test]
    fn dropping_the_hold_releases_it_despite_a_duplicate_descriptor() {
        let tmp = crate::testing::TempDir::new("maintain-locked-probe").unwrap();
        let state = StateDir::open(tmp.path().to_path_buf()).unwrap();
        assert!(!state.maintain_locked().unwrap());
        let path = tmp.path().join(MAINTAIN_LOCK_NAME);
        let file = crate::os::open_lock(&path, "cannot open the maintenance lock").unwrap();
        // A duplicate of the probe's own descriptor, as a forked child would
        // hold it across the probe call until it execs.
        let inherited = file.try_clone().unwrap();
        assert!(!StateDir::maintain_lock_held(file).unwrap());
        // The probe's momentary lock must be gone even though the duplicate
        // is still open: only its explicit unlock releases it, so this fails
        // on a probe that releases by closing alone.
        let probe = File::open(&path).unwrap();
        assert!(
            crate::os::flock(&probe, Mode::Exclusive, false).unwrap(),
            "a duplicate of the probe descriptor kept the maintenance lock held"
        );
        drop(inherited);
    }

    #[test]
    fn validators_reject_unsafe_names_and_paths() {
        for name in ["", ".", "..", "Upper", "a/b", "-a"] {
            assert!(validate_name("name", name).is_err(), "{name:?}");
        }
        for name in ["a", "a-b_c.d", "0"] {
            assert!(validate_name("name", name).is_ok(), "{name:?}");
        }
        for path in ["/a", "a/../b", "a//b", "a/./b", "a\\b"] {
            assert!(validate_relative_path("path", path).is_err(), "{path:?}");
        }
        assert!(validate_relative_path("path", "a/b").is_ok());
    }

    #[test]
    fn area_filename_and_invalid_state_are_rejected() {
        let tmp = crate::testing::TempDir::new("state-read").unwrap();
        let state = StateDir::open(tmp.path().to_path_buf()).unwrap();
        let key = AreaKey::new("test", "area").unwrap();
        let record = crate::area::AreaSpec::new("test", "area", "Builds").into_record();
        state.write_area(&record).unwrap();
        fs::rename(state.area_path(&key), state.areas_dir().join("wrong.json")).unwrap();
        assert_eq!(
            state.read_areas().unwrap_err().kind(),
            ErrorKind::UnknownState
        );
        fs::write(state.volumes_path(), br#"{"schema":"future","volumes":[]}"#).unwrap();
        assert_eq!(
            state.read_volumes().unwrap_err().kind(),
            ErrorKind::UnknownState
        );
    }

    #[test]
    fn invalid_stored_records_are_unknown_state() {
        let tmp = crate::testing::TempDir::new("invalid-state").unwrap();
        let state = StateDir::open(tmp.path().to_path_buf()).unwrap();
        let key = AreaKey::new("test", "area").unwrap();
        let mut record = crate::area::AreaSpec::new("test", "area", "Builds").into_record();
        record.folder = Some("../escape".into());
        fs::write(state.area_path(&key), serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(
            state.read_area(&key).unwrap_err().kind(),
            ErrorKind::UnknownState
        );
        assert_eq!(
            state.read_areas().unwrap_err().kind(),
            ErrorKind::UnknownState
        );
        let volume = crate::volume::VolumeSpec {
            name: "Builds".into(),
            uuid: "invalid".into(),
            mount: tmp.path().to_path_buf(),
            root_dir: String::new(),
            availability: crate::Availability::Permanent,
            durability: crate::Durability::Expendable,
            reserve_bytes: 0,
            floor_bytes: 0,
            ram: None,
            extra: crate::Extra::new(),
        };
        state.write_volumes(&[volume]).unwrap();
        assert!(state.read_volumes().unwrap().is_empty());
    }

    #[test]
    fn invalid_volume_is_skipped_and_preserved_verbatim() {
        let tmp = crate::testing::TempDir::new("invalid-volume-preserved").unwrap();
        let state = StateDir::open(tmp.path().to_path_buf()).unwrap();
        let invalid = r#"{ "name" : "Future", "unknown" : [ 1, 2 ] }"#;
        let valid = crate::volume::VolumeSpec {
            name: "Good".into(),
            uuid: "CAFEBABE-1111-2222-3333-111111111111".into(),
            mount: tmp.path().to_path_buf(),
            root_dir: String::new(),
            availability: crate::Availability::Permanent,
            durability: crate::Durability::Expendable,
            reserve_bytes: 0,
            floor_bytes: 0,
            ram: None,
            extra: crate::Extra::new(),
        };
        fs::write(
            state.volumes_path(),
            format!(
                r#"{{"schema":"barge.volumes/1","volumes":[{},{}]}}"#,
                invalid,
                serde_json::to_string(&valid).unwrap()
            ),
        )
        .unwrap();
        let volumes = state.read_volumes().unwrap();
        assert_eq!(volumes, vec![valid]);
        state.write_volumes(&volumes).unwrap();
        assert!(fs::read_to_string(state.volumes_path())
            .unwrap()
            .contains(invalid));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_ignores_xdg_state_home() {
        const CHILD: &str = "BARGE_TEST_STATE_DISCOVERY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let expected = PathBuf::from(std::env::var_os("HOME").unwrap())
                .join("Library/Application Support/barge");
            assert_eq!(StateDir::discover().unwrap(), expected);
            return;
        }
        let tmp = crate::testing::TempDir::new("state-discovery").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "state::tests::macos_ignores_xdg_state_home"])
            .env(CHILD, "1")
            .env_remove("BARGE_STATE_DIR")
            .env("HOME", tmp.path())
            .env("XDG_STATE_HOME", tmp.child("xdg"))
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn failed_publish_removes_temporary_file() {
        let tmp = crate::testing::TempDir::new("publish").unwrap();
        let destination = tmp.folder("destination").unwrap();
        assert!(publish(&destination, b"data").is_err());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
