//! In-memory registry of active runs, slot exclusivity, staged patches,
//! per-repo mirror locks, and bounded retention eviction.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use barge::run::RunResult;
use barge_machine::{RunStreamEvent, RunStreamEventKind};

use crate::runs::archive::ArchiveBody;
use crate::runs::RunError;

/// Staged patches for uploads that are never started expire after 10 minutes
/// (or the configured log retention, whichever is shorter).
const MAX_STAGED_PATCH_TTL_MS: u64 = 10 * 60 * 1000;

/// Live state and bounded event buffer of one run.
pub(crate) struct RunHandle {
    state: Mutex<RunStreamState>,
    notify: Condvar,
    cancelled: Arc<AtomicBool>,
}

struct RunStreamState {
    /// Live events while the run is active or has attached streams. Cleared
    /// once finished and all active streams have drained so memory stays bounded.
    events: Vec<RunStreamEvent>,
    events_dropped: bool,
    active_streams: usize,
    result: Option<RunResult>,
    finished_unix_ms: Option<u64>,
}

impl fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("RunHandle")
            .field("events", &state.events.len())
            .field("events_dropped", &state.events_dropped)
            .field("active_streams", &state.active_streams)
            .field("finished", &state.result.is_some())
            .field("cancelled", &self.cancelled.load(Ordering::SeqCst))
            .finish()
    }
}

/// Snapshot returned when a client attaches to `GET /v1/runs/<id>/stream`.
pub(crate) enum StreamAttach {
    /// Run is active or still holds its live event buffer.
    Live(StreamGuard),
    /// Run finished and its in-memory event buffer was released; stream from
    /// the retained on-disk log plus the stored [`RunResult`].
    Finished(Box<RunResult>),
}

/// Keeps `active_streams` incremented while a streaming connection is open,
/// releasing the event buffer once the run is finished and the last stream
/// disconnects.
#[derive(Debug)]
pub(crate) struct StreamGuard {
    handle: Arc<RunHandle>,
}

impl StreamGuard {
    pub(crate) fn handle(&self) -> &Arc<RunHandle> {
        &self.handle
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let mut guard = lock(&self.handle.state);
        guard.active_streams = guard.active_streams.saturating_sub(1);
        if guard.active_streams == 0 && guard.result.is_some() {
            guard.events.clear();
            guard.events.shrink_to_fit();
            guard.events_dropped = true;
        }
    }
}

impl RunHandle {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(RunStreamState {
                events: Vec::new(),
                events_dropped: false,
                active_streams: 0,
                result: None,
                finished_unix_ms: None,
            }),
            notify: Condvar::new(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn cancel_flag(&self) -> &Arc<AtomicBool> {
        &self.cancelled
    }

    /// Signal cancellation to the running command's process group.
    /// Returns true if the run was still active when cancelled.
    pub(crate) fn cancel(&self) -> bool {
        let finished = lock(&self.state).result.is_some();
        if finished {
            return false;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        true
    }

    pub(crate) fn is_finished(&self) -> bool {
        lock(&self.state).result.is_some()
    }

    pub(crate) fn result(&self) -> Option<RunResult> {
        lock(&self.state).result.clone()
    }

    pub(crate) fn finished_unix_ms(&self) -> Option<u64> {
        lock(&self.state).finished_unix_ms
    }

    /// Attach a streaming connection to this run.
    pub(crate) fn attach_stream(self: &Arc<Self>) -> StreamAttach {
        let mut guard = lock(&self.state);
        if guard.events_dropped {
            if let Some(result) = guard.result.clone() {
                return StreamAttach::Finished(Box::new(result));
            }
        }
        guard.active_streams += 1;
        StreamAttach::Live(StreamGuard {
            handle: Arc::clone(self),
        })
    }

    /// Wait up to `timeout` for events starting at `cursor`.
    /// Returns `(new_events, finished)`.
    pub(crate) fn read_events_from(
        &self,
        cursor: usize,
        timeout: Duration,
    ) -> (Vec<RunStreamEvent>, bool) {
        let mut guard = lock(&self.state);
        if cursor >= guard.events.len() && guard.result.is_none() {
            let (next_guard, _) = self
                .notify
                .wait_timeout(guard, timeout)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
        let slice = if cursor < guard.events.len() {
            guard.events[cursor..].to_vec()
        } else {
            Vec::new()
        };
        let finished = guard.result.is_some() && cursor + slice.len() >= guard.events.len();
        (slice, finished)
    }

    pub(crate) fn push_event(&self, timestamp_unix_ms: u64, kind: RunStreamEventKind) {
        let mut guard = lock(&self.state);
        let seq = (guard.events.len() as u64) + 1;
        guard
            .events
            .push(RunStreamEvent::new(seq, timestamp_unix_ms, kind));
        self.notify.notify_all();
    }

    pub(crate) fn finish(&self, timestamp_unix_ms: u64, result: RunResult) {
        let mut guard = lock(&self.state);
        guard.result = Some(result.clone());
        guard.finished_unix_ms = Some(timestamp_unix_ms);
        if guard.active_streams == 0 {
            guard.events.clear();
            guard.events.shrink_to_fit();
            guard.events_dropped = true;
        } else {
            let seq = (guard.events.len() as u64) + 1;
            guard.events.push(RunStreamEvent::new(
                seq,
                timestamp_unix_ms,
                RunStreamEventKind::Finished {
                    result: Box::new(result),
                },
            ));
        }
        self.notify.notify_all();
    }
}

#[derive(Debug)]
pub(crate) struct StagedBlob<T> {
    pub(crate) repo_hash: String,
    pub(crate) digest: String,
    pub(crate) data: T,
    staged_unix_ms: u64,
}

#[derive(Debug, Default)]
pub(crate) struct StagedUpload {
    pub(crate) patch: Option<StagedBlob<Vec<u8>>>,
    pub(crate) archive: Option<StagedBlob<ArchiveBody>>,
}

#[derive(Debug, Default)]
struct State {
    active_slots: HashSet<(String, u32)>,
    runs: HashMap<String, Arc<RunHandle>>,
    staged_patches: HashMap<String, StagedBlob<Vec<u8>>>,
    staged_archives: HashMap<String, StagedBlob<ArchiveBody>>,
}

/// Thread-safe registry for active slots, run handles, staged patches/archives
/// and per-repo mirror locks.
#[derive(Debug)]
pub(crate) struct RunRegistry {
    state: Mutex<State>,
    mirror_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    retention_ms: u64,
    patch_ttl_ms: u64,
}

impl RunRegistry {
    pub(crate) fn new(retention_s: u64) -> Self {
        let retention_ms = retention_s.saturating_mul(1000);
        let patch_ttl_ms = retention_ms.min(MAX_STAGED_PATCH_TTL_MS);
        Self {
            state: Mutex::new(State::default()),
            mirror_locks: Mutex::new(HashMap::new()),
            retention_ms,
            patch_ttl_ms,
        }
    }

    pub(crate) fn mirror_lock(&self, repo_hash: &str) -> Arc<Mutex<()>> {
        let mut locks = lock(&self.mirror_locks);
        Arc::clone(
            locks
                .entry(repo_hash.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    pub(crate) fn stage_upload(
        &self,
        request_id: &str,
        repo_hash: &str,
        patch: Option<(String, Vec<u8>)>,
        archive: Option<(String, ArchiveBody)>,
        now_unix_ms: u64,
    ) {
        let mut state = lock(&self.state);
        self.evict_locked(&mut state, now_unix_ms);
        if let Some((digest, data)) = patch {
            state.staged_patches.insert(
                request_id.to_owned(),
                StagedBlob {
                    repo_hash: repo_hash.to_owned(),
                    digest,
                    data,
                    staged_unix_ms: now_unix_ms,
                },
            );
        }
        if let Some((digest, data)) = archive {
            state.staged_archives.insert(
                request_id.to_owned(),
                StagedBlob {
                    repo_hash: repo_hash.to_owned(),
                    digest,
                    data,
                    staged_unix_ms: now_unix_ms,
                },
            );
        }
    }

    /// Reserve `(repo_hash, slot)` and register `request_id`, returning the
    /// new handle and any staged patch/archive for `request_id`.
    ///
    /// Refuses with `BadRequest` (keeping staged payloads intact) if a staged
    /// payload for `request_id` belongs to a different repository.
    pub(crate) fn register_run(
        &self,
        request_id: &str,
        repo: &str,
        repo_hash: &str,
        slot: u32,
        now_unix_ms: u64,
    ) -> std::result::Result<(Arc<RunHandle>, StagedUpload), RunError> {
        let mut state = lock(&self.state);
        self.evict_locked(&mut state, now_unix_ms);

        if state.runs.contains_key(request_id) {
            return Err(RunError::Conflict {
                code: "duplicate_run",
                message: format!("run {request_id:?} already exists"),
            });
        }
        let slot_key = (repo_hash.to_string(), slot);
        if state.active_slots.contains(&slot_key) {
            return Err(RunError::Conflict {
                code: "slot_busy",
                message: format!("repo {repo:?} slot {slot} already has an active run"),
            });
        }
        if let Some(patch) = state.staged_patches.get(request_id) {
            if patch.repo_hash != repo_hash {
                return Err(RunError::BadRequest(format!(
                    "staged patch for {request_id:?} belongs to a different repository"
                )));
            }
        }
        if let Some(archive) = state.staged_archives.get(request_id) {
            if archive.repo_hash != repo_hash {
                return Err(RunError::BadRequest(format!(
                    "staged archive for {request_id:?} belongs to a different repository"
                )));
            }
        }
        let staged = StagedUpload {
            patch: state.staged_patches.remove(request_id),
            archive: state.staged_archives.remove(request_id),
        };
        let handle = Arc::new(RunHandle::new());
        state.active_slots.insert(slot_key);
        state
            .runs
            .insert(request_id.to_string(), Arc::clone(&handle));
        Ok((handle, staged))
    }

    /// Runs accepted and not yet published as finished.
    pub(crate) fn active_count(&self) -> usize {
        lock(&self.state)
            .runs
            .values()
            .filter(|handle| !handle.is_finished())
            .count()
    }

    /// Signal cancellation on every active run and return how many were active.
    pub(crate) fn cancel_all(&self) -> usize {
        let handles: Vec<Arc<RunHandle>> = lock(&self.state).runs.values().cloned().collect();
        handles.into_iter().filter(|handle| handle.cancel()).count()
    }

    pub(crate) fn release_slot(&self, repo_hash: &str, slot: u32) {
        let mut state = lock(&self.state);
        state.active_slots.remove(&(repo_hash.to_string(), slot));
    }

    pub(crate) fn get(&self, request_id: &str, now_unix_ms: u64) -> Option<Arc<RunHandle>> {
        let mut state = lock(&self.state);
        self.evict_locked(&mut state, now_unix_ms);
        state.runs.get(request_id).cloned()
    }

    fn evict_locked(&self, state: &mut State, now_unix_ms: u64) {
        let retention_ms = self.retention_ms;
        state.runs.retain(|_, handle| {
            handle
                .finished_unix_ms()
                .is_none_or(|finished| now_unix_ms.saturating_sub(finished) < retention_ms)
        });
        let patch_ttl_ms = self.patch_ttl_ms;
        state
            .staged_patches
            .retain(|_, patch| now_unix_ms.saturating_sub(patch.staged_unix_ms) < patch_ttl_ms);
        state
            .staged_archives
            .retain(|_, archive| now_unix_ms.saturating_sub(archive.staged_unix_ms) < patch_ttl_ms);
    }
}

/// Drops the active slot if the executor thread exits early or panics.
pub(crate) struct SlotGuard {
    registry: Arc<RunRegistry>,
    repo_hash: String,
    slot: u32,
    released: bool,
}

impl SlotGuard {
    pub(crate) fn new(registry: Arc<RunRegistry>, repo_hash: String, slot: u32) -> Self {
        Self {
            registry,
            repo_hash,
            slot,
            released: false,
        }
    }

    pub(crate) fn release(&mut self) {
        if !self.released {
            self.released = true;
            self.registry.release_slot(&self.repo_hash, self.slot);
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge::run::{LogRef, Platform, RunOutcome, RunStage};

    fn dummy_result() -> RunResult {
        RunResult {
            machine: "pc".to_string(),
            platform: Platform {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
            },
            repo: "https://example.invalid/r.git".to_string(),
            base: "a".repeat(40),
            patch_digest: None,
            tree: "b".repeat(40),
            toolchain: None,
            command: vec!["/bin/true".to_string()],
            started_ms: 1,
            finished_ms: 2,
            waking_ms: None,
            failed_stage: None,
            outcome: RunOutcome::Exited { code: 0 },
            log: LogRef {
                digest: "sha256:00".to_string(),
                location: "/v1/runs/logs/r1".to_string(),
            },
            area: None,
            outputs: Vec::new(),
            source_mode: None,
            image: None,
            mode: None,
            labels: Vec::new(),
        }
    }

    #[test]
    fn finishing_releases_event_buffer_immediately_or_after_last_stream_drops() {
        let handle = Arc::new(RunHandle::new());
        handle.push_event(
            1,
            RunStreamEventKind::Stage {
                stage: RunStage::Syncing,
            },
        );
        assert_eq!(lock(&handle.state).events.len(), 1);

        // With an attached stream, events stay until the StreamGuard drops.
        let StreamAttach::Live(guard) = handle.attach_stream() else {
            panic!("expected live stream");
        };
        handle.finish(2, dummy_result());
        assert!(!lock(&handle.state).events.is_empty());
        drop(guard);
        assert!(lock(&handle.state).events.is_empty());
        assert!(lock(&handle.state).events_dropped);
        assert!(matches!(handle.attach_stream(), StreamAttach::Finished(_)));
    }
}
