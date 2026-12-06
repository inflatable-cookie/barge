//! In-memory registry of active runs, slot exclusivity, staged patches,
//! per-repo mirror locks, and bounded retention eviction.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use barge::run::{RunPhase, RunResult};
use barge_machine::{
    auth, base64, RelayedGitCredential, RunOutputStream, RunStreamEvent, RunStreamEventKind,
};

use crate::runs::archive::ArchiveBody;
use crate::runs::logs::LogWriter;
use crate::runs::service::Service;
use crate::runs::RunError;

/// Staged patches for uploads that are never started expire after 10 minutes
/// (or the configured log retention, whichever is shorter).
const MAX_STAGED_PATCH_TTL_MS: u64 = 10 * 60 * 1000;
/// Maximum number of sealed payload digests retained for replay protection.
const MAX_USED_SEALED_PAYLOADS: usize = 16_384;
const MAX_SERVICE_EVENTS: usize = 128;

/// Pending on-demand Git credential relay request waiting for the initiator's answer.
struct PendingGitCredential {
    reply: Mutex<Option<std::result::Result<RelayedGitCredential, String>>>,
    notify: Condvar,
}

impl PendingGitCredential {
    fn new() -> Self {
        Self {
            reply: Mutex::new(None),
            notify: Condvar::new(),
        }
    }

    fn deliver(&self, answer: std::result::Result<RelayedGitCredential, String>) -> bool {
        let mut guard = lock(&self.reply);
        if guard.is_some() {
            return false;
        }
        *guard = Some(answer);
        self.notify.notify_all();
        true
    }
}

/// Live state and bounded event buffer of one run.
pub(crate) struct RunHandle {
    request_digest: String,
    service: Option<(u32, Service)>,
    log: Mutex<Option<LogWriter>>,
    state: Mutex<RunStreamState>,
    notify: Condvar,
    cancelled: Arc<AtomicBool>,
    pending_credentials: Mutex<HashMap<String, Arc<PendingGitCredential>>>,
}

struct RunStreamState {
    /// Live events while the run is active or has attached streams. Cleared
    /// once finished and all active streams have drained so memory stays bounded.
    events: VecDeque<RunStreamEvent>,
    event_offset: usize,
    events_dropped: bool,
    active_streams: usize,
    ever_streamed: bool,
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
        let disconnected = {
            let mut guard = lock(&self.handle.state);
            guard.active_streams = guard.active_streams.saturating_sub(1);
            if guard.active_streams == 0 && guard.result.is_some() {
                guard.events.clear();
                guard.events.shrink_to_fit();
                guard.events_dropped = true;
            }
            guard.active_streams == 0
        };
        if disconnected {
            self.handle
                .abort_pending_credentials("initiator stream disconnected");
        }
    }
}

impl RunHandle {
    pub(super) fn new(request_digest: String, service: Option<(u32, Service)>) -> Self {
        Self {
            request_digest,
            service,
            log: Mutex::default(),
            state: Mutex::new(RunStreamState {
                events: VecDeque::new(),
                event_offset: 0,
                events_dropped: false,
                active_streams: 0,
                ever_streamed: false,
                result: None,
                finished_unix_ms: None,
            }),
            notify: Condvar::new(),
            cancelled: Arc::new(AtomicBool::new(false)),
            pending_credentials: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn service(&self) -> Option<&Service> {
        self.service.as_ref().map(|(_, service)| service)
    }

    pub(super) fn service_slot(&self) -> Option<u32> {
        self.service.as_ref().map(|(slot, _)| *slot)
    }

    pub(super) fn log(&self) -> &Mutex<Option<LogWriter>> {
        &self.log
    }

    pub(super) fn output(&self, timestamp: u64, stream: RunOutputStream, bytes: &[u8]) {
        if let Some(writer) = lock(&self.log).as_mut() {
            writer.append(bytes);
        }
        if self.service.is_none() {
            self.push_event(
                timestamp,
                RunStreamEventKind::Output {
                    stream,
                    data_base64: base64::encode(bytes),
                },
            );
        }
    }

    pub(crate) fn disconnect(&self) {
        if self.service.is_none() {
            self.cancel();
        }
    }

    pub(crate) fn request_digest(&self) -> &str {
        &self.request_digest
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
        if let Some(service) = self.service() {
            service.stopping();
        }
        self.notify.notify_all();
        self.abort_pending_credentials("run cancelled");
        true
    }

    fn abort_pending_credentials(&self, reason: &str) {
        let pending: Vec<Arc<PendingGitCredential>> = {
            let mut map = lock(&self.pending_credentials);
            map.drain().map(|(_, waiter)| waiter).collect()
        };
        for waiter in pending {
            waiter.deliver(Err(reason.to_owned()));
        }
    }

    /// Emit a [`RunStreamEventKind::GitCredentialRequest`] on this run's live
    /// stream and wait up to `timeout` for the initiator's sealed answer.
    /// Fails fast if no stream is attached, the stream disconnects, or the run
    /// is cancelled.
    pub(crate) fn request_git_credential(
        &self,
        now_unix_ms: u64,
        phase: RunPhase,
        protocol: String,
        host: String,
        path: Option<String>,
        timeout: Duration,
    ) -> std::result::Result<RelayedGitCredential, String> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("run cancelled".to_owned());
        }
        let credential_id = auth::hex(
            &auth::random(16)
                .map_err(|error| format!("cannot generate credential request ID: {error}"))?,
        );
        let waiter = Arc::new(PendingGitCredential::new());
        {
            let mut pending = lock(&self.pending_credentials);
            pending.insert(credential_id.clone(), Arc::clone(&waiter));
        }
        let stream_wait_deadline = Instant::now() + Duration::from_secs(5).min(timeout);
        {
            let mut state = lock(&self.state);
            while state.active_streams == 0 && !state.ever_streamed && state.result.is_none() {
                if self.cancelled.load(Ordering::SeqCst) {
                    lock(&self.pending_credentials).remove(&credential_id);
                    return Err("run cancelled".to_owned());
                }
                let Some(remaining) = stream_wait_deadline.checked_duration_since(Instant::now())
                else {
                    break;
                };
                let (next, _) = self
                    .notify
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
            }
            if state.result.is_some() {
                lock(&self.pending_credentials).remove(&credential_id);
                return Err("run has already finished".to_owned());
            }
            if state.active_streams == 0 {
                lock(&self.pending_credentials).remove(&credential_id);
                return Err("initiator stream is not connected".to_owned());
            }
            self.record_event(
                &mut state,
                now_unix_ms,
                RunStreamEventKind::GitCredentialRequest {
                    credential_id: credential_id.clone(),
                    phase,
                    protocol,
                    host,
                    path,
                },
            );
            self.notify.notify_all();
        }

        let deadline = Instant::now() + timeout;
        let mut reply = lock(&waiter.reply);
        let outcome = loop {
            if let Some(answer) = reply.take() {
                break answer;
            }
            if self.cancelled.load(Ordering::SeqCst) {
                break Err("run cancelled".to_owned());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break Err("git credential relay timed out waiting for initiator".to_owned());
            };
            let (next, _) = waiter
                .notify
                .wait_timeout(reply, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            reply = next;
        };
        drop(reply);
        lock(&self.pending_credentials).remove(&credential_id);
        outcome
    }

    /// Deliver an initiator's answer to a pending Git credential request.
    /// Returns `true` if a waiting request received the answer.
    pub(crate) fn deliver_git_credential(
        &self,
        credential_id: &str,
        answer: std::result::Result<RelayedGitCredential, String>,
    ) -> bool {
        let waiter = lock(&self.pending_credentials).remove(credential_id);
        match waiter {
            Some(waiter) => waiter.deliver(answer),
            None => false,
        }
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
        guard.ever_streamed = true;
        self.notify.notify_all();
        StreamAttach::Live(StreamGuard {
            handle: Arc::clone(self),
        })
    }

    /// Return events after the cursor, the next cursor, and whether the stream ended.
    pub(crate) fn read_events_from(
        &self,
        cursor: usize,
        timeout: Duration,
    ) -> (Vec<RunStreamEvent>, usize, bool) {
        let mut guard = lock(&self.state);
        if cursor >= guard.event_offset + guard.events.len() && guard.result.is_none() {
            (guard, _) = self
                .notify
                .wait_timeout(guard, timeout)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let events = guard
            .events
            .iter()
            .skip(cursor.saturating_sub(guard.event_offset))
            .cloned()
            .collect();
        (
            events,
            guard.event_offset + guard.events.len(),
            guard.result.is_some(),
        )
    }

    fn record_event(&self, state: &mut RunStreamState, timestamp: u64, kind: RunStreamEventKind) {
        if self.service.is_some() && state.events.len() == MAX_SERVICE_EVENTS {
            state.events.pop_front();
            state.event_offset += 1;
        }
        let seq = (state.event_offset + state.events.len()) as u64 + 1;
        state
            .events
            .push_back(RunStreamEvent::new(seq, timestamp, kind));
    }

    pub(crate) fn push_event(&self, timestamp_unix_ms: u64, kind: RunStreamEventKind) {
        let mut guard = lock(&self.state);
        self.record_event(&mut guard, timestamp_unix_ms, kind);
        self.notify.notify_all();
    }

    pub(crate) fn finish(&self, timestamp_unix_ms: u64, result: RunResult) {
        self.abort_pending_credentials("run finished");
        if let Some(service) = self.service() {
            service.finished();
        }
        let mut guard = lock(&self.state);
        guard.result = Some(result.clone());
        guard.finished_unix_ms = Some(timestamp_unix_ms);
        if guard.active_streams == 0 {
            guard.events.clear();
            guard.events.shrink_to_fit();
            guard.events_dropped = true;
        } else {
            self.record_event(
                &mut guard,
                timestamp_unix_ms,
                RunStreamEventKind::Finished {
                    result: Box::new(result),
                },
            );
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
    used_sealed_payloads: HashSet<String>,
    used_sealed_order: VecDeque<String>,
}

/// Thread-safe registry for active slots, run handles, staged patches/archives
/// and per-repo mirror locks.
#[derive(Debug)]
pub(crate) struct RunRegistry {
    state: Mutex<State>,
    mirror_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    retention_ms: u64,
    patch_ttl_ms: u64,
    max_services: u32,
}

impl RunRegistry {
    pub(crate) fn new(retention_s: u64, max_services: u32) -> Self {
        let retention_ms = retention_s.saturating_mul(1000);
        let patch_ttl_ms = retention_ms.min(MAX_STAGED_PATCH_TTL_MS);
        Self {
            state: Mutex::new(State::default()),
            mirror_locks: Mutex::new(HashMap::new()),
            retention_ms,
            patch_ttl_ms,
            max_services,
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

    /// Record `digest` as used, returning `false` if this sealed payload has
    /// already been accepted by this daemon (replay protection).
    pub(crate) fn claim_sealed_payload(&self, digest: String) -> bool {
        let mut state = lock(&self.state);
        if !state.used_sealed_payloads.insert(digest.clone()) {
            return false;
        }
        state.used_sealed_order.push_back(digest);
        while state.used_sealed_order.len() > MAX_USED_SEALED_PAYLOADS {
            if let Some(oldest) = state.used_sealed_order.pop_front() {
                state.used_sealed_payloads.remove(&oldest);
            }
        }
        true
    }

    /// Reserve `(repo_hash, slot)` and register `request_id`, returning the
    /// new handle and any staged patch/archive for `request_id`.
    ///
    /// Refuses with `BadRequest` (keeping staged payloads intact) if a staged
    /// payload for `request_id` belongs to a different repository.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn register_run(
        &self,
        request_id: &str,
        request_digest: String,
        repo: &str,
        repo_hash: &str,
        slot: u32,
        now_unix_ms: u64,
        service: Option<Service>,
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
        let service = service
            .map(|service| {
                let taken: HashSet<u32> = Self::services(&state)
                    .filter_map(|run| run.service_slot())
                    .collect();
                let slot = (0..self.max_services)
                    .find(|slot| !taken.contains(slot))
                    .ok_or_else(|| RunError::Conflict {
                        code: "service_slots_busy",
                        message: format!("all {} service slots are in use", self.max_services),
                    })?;
                Ok((slot, service))
            })
            .transpose()?;
        if service.is_none() && state.active_slots.contains(&slot_key) {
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
        if service.is_none() {
            state.active_slots.insert(slot_key);
        }
        let handle = Arc::new(RunHandle::new(request_digest, service));
        state
            .runs
            .insert(request_id.to_string(), Arc::clone(&handle));
        Ok((handle, staged))
    }

    fn services(state: &State) -> impl Iterator<Item = &Arc<RunHandle>> {
        state
            .runs
            .values()
            .filter(|handle| handle.service().is_some() && !handle.is_finished())
    }

    pub(super) fn live_services(&self) -> Vec<Arc<RunHandle>> {
        Self::services(&lock(&self.state)).cloned().collect()
    }

    /// Protect the orphan check and unlink from a concurrent registration.
    pub(super) fn with_inactive_run(&self, id: &str, prune: impl FnOnce()) {
        let state = lock(&self.state);
        if state.runs.get(id).is_none_or(|run| run.is_finished()) {
            prune();
        }
    }

    /// Runs accepted and not yet published as finished.
    pub(crate) fn active_count(&self) -> usize {
        lock(&self.state)
            .runs
            .values()
            .filter(|handle| !handle.is_finished())
            .count()
    }

    /// Unfinished runs and service runs, counted apart.
    pub(crate) fn awake_counts(&self) -> (usize, usize) {
        let state = lock(&self.state);
        let mut runs = 0;
        let mut services = 0;
        for handle in state.runs.values().filter(|handle| !handle.is_finished()) {
            if handle.service().is_some() {
                services += 1;
            } else {
                runs += 1;
            }
        }
        (runs, services)
    }

    /// Signal cancellation on every active run and return how many were active.
    pub(crate) fn cancel_all(&self) -> usize {
        let handles: Vec<Arc<RunHandle>> = lock(&self.state).runs.values().cloned().collect();
        handles.into_iter().filter(|handle| handle.cancel()).count()
    }

    pub(super) fn discard_run(&self, id: &str) {
        lock(&self.state).runs.remove(id);
    }

    fn release_slot(&self, repo_hash: &str, slot: u32) {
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
            cwd: None,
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
    fn finished_work_leaves_the_awake_counts_before_the_linger_starts() {
        let registry = RunRegistry::new(60, 2);
        let clock = crate::SystemClock;
        let (batch, _) = registry
            .register_run("batch", "digest".to_owned(), "repo", "hash", 0, 1, None)
            .unwrap();
        let service = Service::new(
            "service".to_owned(),
            None,
            Vec::new(),
            &clock,
            Duration::from_secs(60),
            0,
        )
        .unwrap();
        let (service, _) = registry
            .register_run(
                "service",
                "digest".to_owned(),
                "repo",
                "hash",
                0,
                1,
                Some(service),
            )
            .unwrap();
        assert_eq!(registry.awake_counts(), (1, 1));

        // The lock drop after `finish` is the zero-linger release event, so the
        // hand-back must already see the run as finished.
        batch.finish(2, dummy_result());
        assert_eq!(registry.awake_counts(), (0, 1));
        service.finish(2, dummy_result());
        assert_eq!(registry.awake_counts(), (0, 0));
    }

    #[test]
    fn service_slots_stay_reserved_through_teardown_and_do_not_consume_batch_slots() {
        let registry = RunRegistry::new(60, 1);
        let clock = crate::SystemClock;
        let register = |id: &str, is_service: bool| {
            let service = is_service.then(|| {
                Service::new(
                    id.to_owned(),
                    None,
                    Vec::new(),
                    &clock,
                    Duration::from_secs(60),
                    0,
                )
                .unwrap()
            });
            registry.register_run(id, "digest".to_owned(), "repo", "hash", 0, 1, service)
        };
        let (batch, _) = register("batch", false).unwrap();
        let (service, _) = register("service", true).unwrap();
        assert_eq!(registry.active_count(), 2);
        assert_eq!(service.service_slot(), Some(0));
        assert_eq!(registry.live_services().len(), 1);
        assert!(matches!(
            register("second-batch", false),
            Err(RunError::Conflict {
                code: "slot_busy",
                ..
            })
        ));
        service.cancel();
        assert!(matches!(
            register("second-service", true),
            Err(RunError::Conflict {
                code: "service_slots_busy",
                ..
            })
        ));
        service.finish(2, dummy_result());
        let (next, _) = register("second-service", true).unwrap();
        assert_eq!(next.service_slot(), Some(0));
        assert!(!batch.is_finished());
        assert_eq!(registry.active_count(), 2);
    }

    #[test]
    fn finishing_releases_event_buffer_immediately_or_after_last_stream_drops() {
        let handle = Arc::new(RunHandle::new("sha256:test".to_owned(), None));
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
