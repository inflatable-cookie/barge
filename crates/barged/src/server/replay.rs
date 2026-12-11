//! What stops a signed request from being used twice: the nonces seen inside
//! the clock window and, across restarts, the last second accepted from each
//! client.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::lock;
use crate::state::DaemonState;
use crate::Result;

/// How far a request's timestamp may be from the daemon's clock, and so how
/// long its nonce is remembered.
pub(super) const CLOCK_WINDOW_S: u64 = 60;
/// Nonces remembered per client inside that window.
const MAX_NONCES_PER_CLIENT: usize = 10_000;

/// Only verified requests are recorded.
#[derive(Debug)]
pub(super) struct ReplayGuard {
    started_s: u64,
    per_client: usize,
    /// Nonces by client, each with its expiry. Capped per client so that one
    /// client cannot fill the cache for the rest.
    nonces: Mutex<HashMap<String, HashMap<String, u64>>>,
    /// The last second accepted from each client before this daemon started.
    /// Its nonces are forgotten, so nothing up to that second is taken again,
    /// however far ahead the client's clock was.
    before_start: HashMap<String, u64>,
    /// The same, including what has been accepted since; as persisted.
    latest: Mutex<HashMap<String, u64>>,
    state: Arc<DaemonState>,
}

impl ReplayGuard {
    /// A guard for a daemon that started at `started_s`, in Unix seconds.
    pub(super) fn open(state: Arc<DaemonState>, started_s: u64) -> Result<Self> {
        let before_start = state.last_accepted()?;
        Ok(Self {
            started_s,
            per_client: MAX_NONCES_PER_CLIENT,
            nonces: Mutex::default(),
            latest: Mutex::new(before_start.clone()),
            before_start,
            state,
        })
    }

    /// Whether a request signed at `seconds` could have been accepted by an
    /// earlier run of this daemon.
    pub(super) fn predates_start(&self, client: &str, seconds: u64) -> bool {
        seconds < self.started_s
            || self
                .before_start
                .get(client)
                .is_some_and(|last| seconds <= *last)
    }

    pub(super) fn seen(&self, client: &str, nonce: &str, now_s: u64) -> bool {
        lock(&self.nonces)
            .get(client)
            .and_then(|nonces| nonces.get(nonce))
            .is_some_and(|expiry| *expiry >= now_s)
    }

    /// Record a request signed at `seconds`. False when its nonce was already
    /// used or the client's share of the cache is full. An error means it could
    /// not be persisted, and the request must be refused.
    pub(super) fn admit(
        &self,
        client: &str,
        nonce: &str,
        seconds: u64,
        now_s: u64,
    ) -> Result<bool> {
        {
            let mut clients = lock(&self.nonces);
            let nonces = clients.entry(client.to_owned()).or_default();
            nonces.retain(|_, expiry| *expiry >= now_s);
            if nonces.len() >= self.per_client || nonces.contains_key(nonce) {
                return Ok(false);
            }
            nonces.insert(nonce.to_owned(), seconds.saturating_add(CLOCK_WINDOW_S));
        }
        // Held across the write, so a request in the same second waits until
        // that second is on disk.
        let mut latest = lock(&self.latest);
        if latest.get(client).is_none_or(|last| seconds > *last) {
            let mut next = latest.clone();
            // Older seconds are outside the clock window anyway.
            next.retain(|_, last| last.saturating_add(CLOCK_WINDOW_S) >= now_s);
            next.insert(client.to_owned(), seconds);
            self.state.save_last_accepted(&next)?;
            *latest = next;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_client_cannot_fill_the_nonce_cache_for_another() {
        let temp = barge::testing::TempDir::new("barged-replay-cap").unwrap();
        let state = Arc::new(DaemonState::open(temp.path(), None, 0).unwrap());
        let mut guard = ReplayGuard::open(state, 0).unwrap();
        guard.per_client = 2;
        assert!(guard.admit("noisy", "a", 50, 50).unwrap());
        assert!(!guard.admit("noisy", "a", 50, 50).unwrap(), "a replay");
        assert!(guard.admit("noisy", "b", 50, 50).unwrap());
        assert!(!guard.admit("noisy", "c", 50, 50).unwrap(), "share is full");
        assert!(guard.admit("quiet", "c", 50, 50).unwrap());
        assert!(guard.seen("noisy", "a", 50));
        assert!(!guard.seen("quiet", "a", 50));
        // Expiry frees the share.
        assert!(guard.admit("noisy", "c", 111, 111).unwrap());
    }

    #[test]
    fn a_restarted_guard_refuses_up_to_each_clients_last_second() {
        let temp = barge::testing::TempDir::new("barged-replay-restart").unwrap();
        let state = Arc::new(DaemonState::open(temp.path(), None, 0).unwrap());
        let first = ReplayGuard::open(Arc::clone(&state), 100).unwrap();
        assert!(first.admit("ahead", "a", 150, 100).unwrap());
        assert!(first.admit("ahead", "b", 140, 100).unwrap());
        assert!(first.admit("exact", "c", 100, 100).unwrap());
        // Restarted within the same second.
        let second = ReplayGuard::open(Arc::clone(&state), 100).unwrap();
        assert!(second.predates_start("ahead", 150));
        assert!(!second.predates_start("ahead", 151));
        assert!(second.predates_start("exact", 100));
        assert!(!second.predates_start("exact", 101));
        assert!(second.predates_start("other", 99));
        assert!(!second.predates_start("other", 100));
        // A restart that saw no requests keeps the floor.
        let third = ReplayGuard::open(state, 101).unwrap();
        assert!(third.predates_start("ahead", 150));
    }
}
