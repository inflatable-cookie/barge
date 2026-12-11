//! Persistent log storage for remote runs inside a Barge area, with
//! SHA-256 digests and bounded time-based retention pruning.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind as IoErrorKind, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::time::UNIX_EPOCH;

use barge::run::{LogRef, OutputRecord, OutputStatus};
use barge::Hold;
use barge_machine::auth;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::registry::RunRegistry;
use crate::{Error, Result};

const META_SUFFIX: &str = ".meta.json";
const LOG_SUFFIX: &str = ".log";
const OUTPUT_SUFFIX: &str = ".output";
const SERVICE_LOG_CAP: usize = 1024 * 1024;
pub(super) const SERVICE_LOG_TAIL_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogMeta {
    request_id: String,
    digest: String,
    location: String,
    created_unix_ms: u64,
    /// Logical end offset of a service's circular log, if this is a service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ring_end: Option<u64>,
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

/// A retained log opened for reading: its reference, and where its bytes lie
/// in the file, oldest first. A service's ring has wrapped into two pieces.
pub(crate) struct RetainedLog {
    pub(crate) log: LogRef,
    file: File,
    spans: [(u64, u64); 2],
}

impl RetainedLog {
    pub(crate) fn len(&self) -> u64 {
        self.spans.iter().map(|(_, length)| length).sum()
    }

    /// The log's bytes from the start.
    pub(crate) fn reader(&self) -> RetainedLogReader<'_> {
        RetainedLogReader {
            file: &self.file,
            spans: self.spans,
        }
    }
}

pub(crate) struct RetainedLogReader<'a> {
    file: &'a File,
    spans: [(u64, u64); 2],
}

impl Read for RetainedLogReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let Some((offset, length)) = self.spans.iter_mut().find(|(_, length)| *length > 0) else {
            return Ok(0);
        };
        let wanted = usize::try_from(*length).map_or(buffer.len(), |left| left.min(buffer.len()));
        let count = self.file.read_at(&mut buffer[..wanted], *offset)?;
        if count == 0 && wanted > 0 {
            return Err(IoErrorKind::UnexpectedEof.into());
        }
        *offset += count as u64;
        *length -= count as u64;
        Ok(count)
    }
}

/// Where a service ring holds its retained bytes, given its logical end.
fn ring_spans(end: u64) -> [(u64, u64); 2] {
    let cap = SERVICE_LOG_CAP as u64;
    let size = end.min(cap);
    let offset = (end - size) % cap;
    let first = size.min(cap - offset);
    [(offset, first), (0, size - first)]
}

/// Manages full run logs in one Barge-owned directory with bounded retention.
#[derive(Debug, Clone)]
pub(crate) struct LogStore {
    dir: PathBuf,
    retention_ms: u64,
    registry: Weak<RunRegistry>,
}

impl LogStore {
    pub(crate) fn new(dir: PathBuf, retention_s: u64, registry: Weak<RunRegistry>) -> Self {
        Self {
            dir,
            retention_ms: retention_s.saturating_mul(1000),
            registry,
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
    pub(crate) fn create_writer(
        &self,
        request_id: &str,
        now_unix_ms: u64,
        service: bool,
        hold: Hold,
    ) -> Result<LogWriter> {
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
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| {
                Error::new(format!("cannot create log {}: {error}", path.display()))
            })?;
        Ok(LogWriter {
            store: self.clone(),
            _hold: hold,
            request_id: request_id.to_string(),
            file,
            hasher: Sha256::new(),
            ring_end: service.then_some(0),
            write_failed: false,
        })
    }

    /// Open the retained log of `request_id` for streaming, pruning expired
    /// logs first.
    pub(crate) fn open(&self, request_id: &str, now_unix_ms: u64) -> Result<Option<RetainedLog>> {
        self.prune_expired(now_unix_ms);
        let Some(meta) = self.read_meta(request_id)? else {
            return Ok(None);
        };
        let log_path = self.log_path(request_id);
        let opened = File::open(&log_path).and_then(|file| {
            let spans = match meta.ring_end {
                Some(end) => ring_spans(end),
                None => [(0, file.metadata()?.len()), (0, 0)],
            };
            Ok((file, spans))
        });
        match opened {
            Ok((file, spans)) => Ok(Some(RetainedLog {
                log: LogRef {
                    digest: meta.digest,
                    location: meta.location,
                },
                file,
                spans,
            })),
            Err(error) if error.kind() == IoErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::new(format!(
                "cannot read log {}: {error}",
                log_path.display()
            ))),
        }
    }

    pub(super) fn read_service_chunk(
        &self,
        id: &str,
        now: u64,
        cursor: Option<u64>,
    ) -> Result<Option<LogChunk>> {
        self.prune_expired(now);
        let Some(end) = self.read_meta(id)?.and_then(|meta| meta.ring_end) else {
            return Ok(None);
        };
        File::open(self.log_path(id))
            .and_then(|file| read_ring(&file, end, cursor, SERVICE_LOG_TAIL_BYTES))
            .map(Some)
            .map_err(|error| Error::new(format!("cannot read service log {id:?}: {error}")))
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
        let (Some(registry), Ok(entries)) = (self.registry.upgrade(), fs::read_dir(&self.dir))
        else {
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
                    orphans.push((request_id.to_owned(), path));
                }
            } else if let Some(stem) = name.strip_suffix(OUTPUT_SUFFIX) {
                // `<request id>.<index>.output`; a request ID has no dots.
                if let Some((owner, _)) = stem.split_once('.') {
                    if !self.meta_path(owner).exists() {
                        orphans.push((owner.to_owned(), path));
                    }
                }
            }
        }
        for (id, path) in orphans {
            if file_mtime_unix_ms(&path)
                .is_some_and(|mtime| now_unix_ms.saturating_sub(mtime) >= self.retention_ms)
            {
                registry.with_inactive_run(&id, || {
                    // An active writer may have published metadata since the scan.
                    if !self.meta_path(&id).exists() {
                        let _ = fs::remove_file(&path);
                    }
                });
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
    _hold: Hold,
    request_id: String,
    file: File,
    hasher: Sha256,
    ring_end: Option<u64>,
    write_failed: bool,
}

impl LogWriter {
    pub(crate) fn append(&mut self, bytes: &[u8]) {
        if self.write_failed {
            return;
        }
        if let Some(end) = &mut self.ring_end {
            self.write_failed = write_ring(&self.file, end, bytes).is_err();
        } else if self.file.write_all(bytes).is_ok() {
            self.hasher.update(bytes);
        } else {
            self.write_failed = true;
        }
    }

    pub(super) fn read_service_chunk(&self, cursor: Option<u64>) -> std::io::Result<LogChunk> {
        if self.write_failed {
            return Err(std::io::Error::other("cannot write service log"));
        }
        read_ring(
            &self.file,
            self.ring_end.unwrap_or_default(),
            cursor,
            SERVICE_LOG_TAIL_BYTES,
        )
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
        if let Some(end) = self.ring_end {
            match read_ring(&self.file, end, Some(0), SERVICE_LOG_CAP) {
                Ok(chunk) => self.hasher.update(chunk.bytes),
                Err(_) => self.write_failed = true,
            }
        }
        let digest = format!("sha256:{}", auth::hex(&self.hasher.finalize()));
        let location = LogStore::location_for(&self.request_id);
        if !self.write_failed {
            let meta = LogMeta {
                request_id: self.request_id.clone(),
                digest: digest.clone(),
                location: location.clone(),
                created_unix_ms: finished_unix_ms,
                ring_end: self.ring_end,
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

pub(crate) struct LogChunk {
    pub(crate) next: u64,
    pub(crate) bytes: Vec<u8>,
    pub(crate) finished: bool,
}

fn read_ring(
    file: &File,
    end: u64,
    cursor: Option<u64>,
    limit: usize,
) -> std::io::Result<LogChunk> {
    let cap = SERVICE_LOG_CAP as u64;
    let start = cursor
        .unwrap_or_else(|| end.saturating_sub(limit as u64))
        .clamp(end.saturating_sub(cap), end);
    let size = (end - start).min(limit as u64) as usize;
    let offset = start % cap;
    let split = size.min(SERVICE_LOG_CAP - offset as usize);
    let mut bytes = vec![0; size];
    file.read_exact_at(&mut bytes[..split], offset)?;
    file.read_exact_at(&mut bytes[split..], 0)?;
    let next = start + size as u64;
    Ok(LogChunk {
        next,
        bytes,
        finished: next == end,
    })
}

fn write_ring(file: &File, end: &mut u64, mut bytes: &[u8]) -> std::io::Result<()> {
    let cap = SERVICE_LOG_CAP as u64;
    if bytes.len() > SERVICE_LOG_CAP {
        let skip = bytes.len() - SERVICE_LOG_CAP;
        *end += skip as u64;
        bytes = &bytes[skip..];
    }
    let offset = *end % cap;
    let split = bytes.len().min(SERVICE_LOG_CAP - offset as usize);
    file.write_all_at(&bytes[..split], offset)?;
    file.write_all_at(&bytes[split..], 0)?;
    *end += bytes.len() as u64;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use barge::testing::TempDir;

    #[test]
    fn pruning_preserves_an_old_live_log_until_its_handle_is_gone() {
        use std::fs::FileTimes;
        use std::sync::Arc;
        use std::time::Duration;

        use super::super::service::Service;
        use crate::SystemClock;

        let temp = TempDir::new("live-service-log").unwrap();
        let retention = 7 * 24 * 3600;
        let registry = Arc::new(RunRegistry::new(retention, 1));
        let service = Service::new(
            "quiet".to_owned(),
            None,
            Vec::new(),
            &SystemClock,
            Duration::from_secs(3600),
            0,
        )
        .unwrap();
        let (handle, _) = registry
            .register_run(
                "quiet",
                "digest".to_owned(),
                "repo",
                "hash",
                0,
                0,
                Some(service),
            )
            .unwrap();
        let store = LogStore::new(
            temp.path().to_path_buf(),
            retention,
            Arc::downgrade(&registry),
        );
        for id in ["quiet", "orphan"] {
            let file = File::create(store.log_path(id)).unwrap();
            file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1)))
                .unwrap();
        }
        let now = (retention + 2) * 1000;
        handle.cancel();
        store.prune_expired(now);
        assert!(
            store.log_path("quiet").exists(),
            "a stopping service can still write output"
        );
        assert!(!store.log_path("orphan").exists());
        registry.discard_run("quiet");
        store.prune_expired(now);
        assert!(!store.log_path("quiet").exists());
    }

    #[test]
    fn service_log_wraps_and_resumes_lagging_follower_at_oldest_retained_byte() {
        let temp = TempDir::new("service-log-ring").unwrap();
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(temp.child("ring"))
            .unwrap();
        let mut end = 0;
        write_ring(&file, &mut end, &vec![b'a'; SERVICE_LOG_CAP - 1]).unwrap();
        write_ring(&file, &mut end, b"bcde").unwrap();
        assert_eq!(file.metadata().unwrap().len(), SERVICE_LOG_CAP as u64);
        let tail = read_ring(&file, end, None, 4).unwrap();
        assert_eq!(tail.bytes, b"bcde");
        assert!(tail.finished);
        let lagging = read_ring(&file, end, Some(0), 10).unwrap();
        assert_eq!(lagging.bytes, b"aaaaaaaaaa");
        assert_eq!(lagging.next, 13);
        assert!(!lagging.finished);
        let caught_up = read_ring(&file, end, Some(tail.next), 10).unwrap();
        assert!(caught_up.finished);
        assert!(caught_up.bytes.is_empty());

        // A fetch reads the same retained bytes, oldest first.
        let retained = RetainedLog {
            log: LogRef {
                digest: String::new(),
                location: String::new(),
            },
            file,
            spans: ring_spans(end),
        };
        let mut bytes = Vec::new();
        retained.reader().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, retained.len());
        let held = read_ring(&retained.file, end, Some(0), SERVICE_LOG_CAP).unwrap();
        assert_eq!(bytes, held.bytes);
    }
}
