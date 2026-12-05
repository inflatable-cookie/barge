//! Persistent log storage for remote runs inside a Barge area, with
//! SHA-256 digests and bounded time-based retention pruning.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind as IoErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use barge::run::{LogRef, OutputRecord, OutputStatus};
use barge_machine::{auth, base64, RunLogResponse};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

const META_SUFFIX: &str = ".meta.json";
const LOG_SUFFIX: &str = ".log";
const OUTPUT_SUFFIX: &str = ".output";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogMeta {
    request_id: String,
    digest: String,
    location: String,
    created_unix_ms: u64,
    /// One record per declared output, in declaration order. Each collected
    /// output's bytes sit in their own file, pruned with this record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    outputs: Vec<OutputRecord>,
}

/// A collected output opened for streaming, with its recorded size and digest.
pub(crate) struct RetainedOutput {
    pub(crate) file: File,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

/// Manages full run logs in one Barge-owned directory with bounded retention.
#[derive(Debug, Clone)]
pub(crate) struct LogStore {
    dir: PathBuf,
    retention_ms: u64,
}

impl LogStore {
    pub(crate) fn new(dir: PathBuf, retention_s: u64) -> Self {
        Self {
            dir,
            retention_ms: retention_s.saturating_mul(1000),
        }
    }

    /// Location string placed in [`LogRef::location`] for `request_id`.
    pub(crate) fn location_for(request_id: &str) -> String {
        format!("/v1/runs/logs/{request_id}")
    }

    /// Whether an unexpired log record already exists for `request_id`.
    pub(crate) fn exists(&self, request_id: &str, now_unix_ms: u64) -> bool {
        self.prune_expired(now_unix_ms);
        self.meta_path(request_id).exists()
    }

    /// Open a streaming writer for `request_id`'s raw log bytes. Refuses to
    /// overwrite an existing log whose metadata is already recorded.
    pub(crate) fn create_writer(&self, request_id: &str, now_unix_ms: u64) -> Result<LogWriter> {
        self.prune_expired(now_unix_ms);
        fs::create_dir_all(&self.dir).map_err(|error| {
            Error::new(format!(
                "cannot create run log directory {}: {error}",
                self.dir.display()
            ))
        })?;
        if self.meta_path(request_id).exists() {
            return Err(Error::new(format!(
                "log for run {request_id:?} already exists"
            )));
        }
        let path = self.log_path(request_id);
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)
            .map_err(|error| {
                Error::new(format!("cannot create log {}: {error}", path.display()))
            })?;
        Ok(LogWriter {
            store: self.clone(),
            request_id: request_id.to_string(),
            file,
            hasher: Sha256::new(),
            write_failed: false,
        })
    }

    /// Fetch a retained log by `request_id`, pruning expired logs first.
    pub(crate) fn fetch(
        &self,
        request_id: &str,
        now_unix_ms: u64,
    ) -> Result<Option<RunLogResponse>> {
        self.prune_expired(now_unix_ms);
        let Some(meta) = self.read_meta(request_id)? else {
            return Ok(None);
        };
        let log_path = self.log_path(request_id);
        let bytes = match fs::read(&log_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == IoErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(Error::new(format!(
                    "cannot read log {}: {error}",
                    log_path.display()
                )))
            }
        };
        Ok(Some(RunLogResponse::new(
            LogRef {
                digest: meta.digest,
                location: meta.location,
            },
            base64::encode(&bytes),
        )))
    }

    /// Open collected output `index` of `request_id` for streaming. `None` when
    /// the run kept no such output or it was not collected.
    pub(crate) fn fetch_output(
        &self,
        request_id: &str,
        index: usize,
        now_unix_ms: u64,
    ) -> Result<Option<RetainedOutput>> {
        self.prune_expired(now_unix_ms);
        let Some(meta) = self.read_meta(request_id)? else {
            return Ok(None);
        };
        let Some(record) = meta.outputs.get(index) else {
            return Ok(None);
        };
        let (OutputStatus::Collected, Some(bytes), Some(sha256)) =
            (record.status, record.bytes, record.sha256.clone())
        else {
            return Ok(None);
        };
        match File::open(self.output_path(request_id, index)) {
            Ok(file) => Ok(Some(RetainedOutput {
                file,
                bytes,
                sha256,
            })),
            Err(error) if error.kind() == IoErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::new(format!(
                "cannot open output {index} of run {request_id:?}: {error}"
            ))),
        }
    }

    /// Create the file that will hold collected output `index`. Its bytes are
    /// not recorded as retained until the run's metadata is written.
    pub(crate) fn create_output(&self, request_id: &str, index: usize) -> std::io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(self.output_path(request_id, index))
    }

    /// Remove output `index`'s file, if one was created. Used when collection
    /// fails part way through.
    pub(crate) fn remove_output(&self, request_id: &str, index: usize) {
        let _ = fs::remove_file(self.output_path(request_id, index));
    }

    fn read_meta(&self, request_id: &str) -> Result<Option<LogMeta>> {
        let meta_path = self.meta_path(request_id);
        let meta_bytes = match fs::read(&meta_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == IoErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(Error::new(format!(
                    "cannot read log metadata {}: {error}",
                    meta_path.display()
                )))
            }
        };
        serde_json::from_slice(&meta_bytes)
            .map(Some)
            .map_err(|error| {
                Error::new(format!(
                    "cannot parse log metadata {}: {error}",
                    meta_path.display()
                ))
            })
    }

    /// Remove logs older than `retention_ms` relative to `now_unix_ms`,
    /// including orphan `.log` files that have no `.meta.json`.
    pub(crate) fn prune_expired(&self, now_unix_ms: u64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut orphans = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(request_id) = name.strip_suffix(META_SUFFIX) {
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let Ok(meta) = serde_json::from_slice::<LogMeta>(&bytes) else {
                    continue;
                };
                if now_unix_ms.saturating_sub(meta.created_unix_ms) >= self.retention_ms {
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_file(self.log_path(request_id));
                    for index in 0..meta.outputs.len() {
                        self.remove_output(request_id, index);
                    }
                }
            } else if let Some(request_id) = name.strip_suffix(LOG_SUFFIX) {
                if !self.meta_path(request_id).exists() {
                    orphans.push(path);
                }
            } else if let Some(stem) = name.strip_suffix(OUTPUT_SUFFIX) {
                // `<request id>.<index>.output`; a request ID has no dots.
                let owner = stem.split_once('.').map(|(request_id, _)| request_id);
                if owner.is_some_and(|request_id| !self.meta_path(request_id).exists()) {
                    orphans.push(path);
                }
            }
        }
        for path in orphans {
            if let Some(mtime_ms) = file_mtime_unix_ms(&path) {
                if now_unix_ms.saturating_sub(mtime_ms) >= self.retention_ms {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    fn log_path(&self, request_id: &str) -> PathBuf {
        self.dir.join(format!("{request_id}{LOG_SUFFIX}"))
    }

    fn output_path(&self, request_id: &str, index: usize) -> PathBuf {
        self.dir
            .join(format!("{request_id}.{index}{OUTPUT_SUFFIX}"))
    }

    fn meta_path(&self, request_id: &str) -> PathBuf {
        self.dir.join(format!("{request_id}{META_SUFFIX}"))
    }
}

/// Appends raw command output bytes and computes the final SHA-256 [`LogRef`].
#[derive(Debug)]
pub(crate) struct LogWriter {
    store: LogStore,
    request_id: String,
    file: File,
    hasher: Sha256,
    write_failed: bool,
}

impl LogWriter {
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        if self.write_failed {
            return;
        }
        if self.file.write_all(bytes).is_ok() {
            self.hasher.update(bytes);
        } else {
            self.write_failed = true;
        }
    }

    /// The store the run's log and outputs are kept in.
    pub(crate) fn store(&self) -> &LogStore {
        &self.store
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Write the run's metadata, which makes its log and `outputs` retained.
    pub(crate) fn finish(mut self, finished_unix_ms: u64, outputs: Vec<OutputRecord>) -> LogRef {
        if self.file.flush().is_err() {
            self.write_failed = true;
        }
        let digest = format!("sha256:{}", auth::hex(&self.hasher.finalize()));
        let location = LogStore::location_for(&self.request_id);
        if !self.write_failed {
            let meta = LogMeta {
                request_id: self.request_id.clone(),
                digest: digest.clone(),
                location: location.clone(),
                created_unix_ms: finished_unix_ms,
                outputs,
            };
            if let Ok(encoded) = serde_json::to_vec(&meta) {
                let meta_path = self.store.meta_path(&self.request_id);
                if let Err(error) = write_atomic(&meta_path, &encoded) {
                    eprintln!(
                        "barged: cannot write log metadata {}: {error}",
                        meta_path.display()
                    );
                }
            }
        }
        self.store.prune_expired(finished_unix_ms);
        LogRef { digest, location }
    }
}

fn file_mtime_unix_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let result = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
