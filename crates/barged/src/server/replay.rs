//! What stops a signed request from being used twice: the nonces seen inside
//! the clock window and, across restarts, a hold on whatever an earlier run
//! could have been sent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::lock;
use crate::state::DaemonState;
use crate::Result;

/// How far behind the daemon's clock a request's timestamp may be, and so how
/// long its nonce is remembered.
pub(super) const CLOCK_BEHIND_S: u64 = 60;
/// How far ahead. A restarted daemon holds clients for this long, since an
/// earlier run could have been sent anything signed up to then, so it is kept
/// well inside the minute a client waits for a machine to wake.
pub(super) const CLOCK_AHEAD_S: u64 = 5;
/// Nonces remembered per client inside that window.
const MAX_NONCES_PER_CLIENT: usize = 10_000;

/// Only verified requests are recorded.
#[derive(Debug)]
pub(super) struct ReplayGuard {
    started_s: u64,
    /// The newest timestamp an earlier run could have been sent. None on the
    /// first run.
    held_through_s: Option<u64>,
    per_client: usize,
    /// Nonces by client, each with its expiry. Capped per client so that one
    /// client cannot fill the cache for the rest.
    nonces: Mutex<HashMap<String, HashMap<String, u64>>>,
    /// The newest second recorded for each client before this daemon started.
    /// Its nonces are forgotten, so nothing up to that second is taken again,
    /// even if the daemon's clock has since gone back.
    before_start: HashMap<String, u64>,
    /// The same, including what has been accepted since; as persisted.
    latest: Mutex<HashMap<String, u64>>,
    state: Arc<DaemonState>,
}

impl ReplayGuard {
    /// A guard for a daemon that started at `started_s`, in Unix seconds.
    pub(super) fn open(state: Arc<DaemonState>, started_s: u64) -> Result<Self> {
        let before_start = state.last_accepted()?;
        let held_through_s = state
            .ran_before()
            .then(|| started_s.saturating_add(CLOCK_AHEAD_S));
        Ok(Self {
            started_s,
            held_through_s,
            per_client: MAX_NONCES_PER_CLIENT,
            nonces: Mutex::default(),
            latest: Mutex::new(before_start.clone()),
            before_start,
            state,
        })
    }

    /// Whether a request signed at `seconds` could have been sent to an
    /// earlier run of this daemon, whether or not that run saw it.
    pub(super) fn predates_start(&self, client: &str, seconds: u64) -> bool {
        seconds < self.started_s
            || self.held_through_s.is_some_and(|last| seconds <= last)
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
            nonces.insert(nonce.to_owned(), seconds.saturating_add(CLOCK_BEHIND_S));
        }
        // Held across the write, so a request in the same second waits until
        // that second is on disk.
        let mut latest = lock(&self.latest);
        if latest.get(client).is_none_or(|last| seconds > *last) {
            let mut next = latest.clone();
            // Older seconds are outside the clock window anyway.
            next.retain(|_, last| last.saturating_add(CLOCK_BEHIND_S) >= now_s);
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

    fn restarted(temp: &barge::testing::TempDir, started_s: u64) -> ReplayGuard {
        let state = Arc::new(DaemonState::open(temp.path(), None, 0).unwrap());
        ReplayGuard::open(state, started_s).unwrap()
    }

    #[test]
    fn a_restarted_guard_holds_what_an_earlier_run_could_have_been_sent() {
        let temp = barge::testing::TempDir::new("barged-replay-hold").unwrap();
        let first = restarted(&temp, 100);
        // There is no earlier run to hold for.
        assert!(first.predates_start("mac", 99));
        assert!(!first.predates_start("mac", 100));
        // Restarted within the same second, having accepted nothing.
        let second = restarted(&temp, 100);
        assert!(second.predates_start("mac", 100 + CLOCK_AHEAD_S));
        assert!(!second.predates_start("mac", 101 + CLOCK_AHEAD_S));
    }

    #[test]
    fn a_restarted_guard_remembers_each_clients_newest_second_if_its_clock_goes_back() {
        let temp = barge::testing::TempDir::new("barged-replay-back").unwrap();
        let first = restarted(&temp, 1_000);
        assert!(first.admit("mac", "a", 1_000, 1_000).unwrap());
        assert!(first.admit("mac", "b", 990, 1_000).unwrap());
        let second = restarted(&temp, 500);
        assert!(second.predates_start("mac", 1_000));
        assert!(!second.predates_start("mac", 1_001));
        assert!(!second.predates_start("deck", 600));
        // A restart that saw no requests keeps the mark.
        assert!(restarted(&temp, 501).predates_start("mac", 1_000));
    }
}
