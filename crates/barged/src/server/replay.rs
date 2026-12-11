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
    /// Everything signed up to here is held, whoever signed it: an earlier run
    /// could have been sent it. None on the first run.
    held_through_s: Option<u64>,
    per_client: usize,
    /// Nonces by client, each with its expiry. Capped per client so that one
    /// client cannot fill the cache for the rest.
    nonces: Mutex<HashMap<String, HashMap<String, u64>>>,
    /// By client, a second up to which nothing more is taken: what was recorded
    /// before this daemon started, and anything refused since that could
    /// otherwise be used later.
    barred: Mutex<HashMap<String, u64>>,
    marks: Mutex<Marks>,
    state: Arc<DaemonState>,
}

/// The newest second recorded for each client, as it should be on disk.
#[derive(Debug)]
struct Marks {
    by_client: HashMap<String, u64>,
    /// The last write failed.
    unsaved: bool,
}

impl ReplayGuard {
    /// A guard for a daemon that started at `started_s`, in Unix seconds.
    pub(super) fn open(state: Arc<DaemonState>, started_s: u64) -> Result<Self> {
        let record = state.replay_record()?;
        // Only a daemon that stopped cleanly says how long to hold for. After
        // anything else, hold as long as whatever it refused or accepted could
        // still be used.
        let longest = started_s.saturating_add(CLOCK_BEHIND_S);
        let held_through_s = state.ran_before().then(|| {
            record
                .as_ref()
                .and_then(|record| record.held_through_s)
                .map_or(longest, |held| {
                    held.clamp(started_s.saturating_add(CLOCK_AHEAD_S), longest)
                })
        });
        let by_client = record.map(|record| record.by_client).unwrap_or_default();
        Ok(Self {
            started_s,
            held_through_s,
            per_client: MAX_NONCES_PER_CLIENT,
            nonces: Mutex::default(),
            barred: Mutex::new(by_client.clone()),
            marks: Mutex::new(Marks {
                by_client,
                unsaved: false,
            }),
            state,
        })
    }

    /// Mark the record as a serving daemon's, before the first request. Unless
    /// [`Self::finish`] follows, even if nothing more can be written, the next
    /// start holds the whole window.
    pub(super) fn begin(&self) -> Result<()> {
        let marks = lock(&self.marks);
        self.state.save_replay_record(None, &marks.by_client)
    }

    /// Record a clean stop, once nothing more will be authorized.
    pub(super) fn finish(&self) {
        let marks = lock(&self.marks);
        let held_through_s = self.held_through_s.unwrap_or_default();
        if let Err(error) = self
            .state
            .save_replay_record(Some(held_through_s), &marks.by_client)
        {
            eprintln!(
                "barged: cannot record a clean stop, so the next start holds longer: {error}"
            );
        }
    }

    /// Whether a request signed at `seconds` could have been sent to an earlier
    /// run of this daemon, or is no newer than one already refused.
    pub(super) fn predates_start(&self, client: &str, seconds: u64) -> bool {
        seconds < self.started_s
            || self.held_through_s.is_some_and(|last| seconds <= last)
            || lock(&self.barred)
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
        let full = {
            let mut clients = lock(&self.nonces);
            let nonces = clients.entry(client.to_owned()).or_default();
            nonces.retain(|_, expiry| *expiry >= now_s);
            if nonces.contains_key(nonce) {
                return Ok(false);
            }
            let full = nonces.len() >= self.per_client;
            if !full {
                nonces.insert(nonce.to_owned(), seconds.saturating_add(CLOCK_BEHIND_S));
            }
            full
        };
        if full {
            // Refused now, so it must not be taken once there is room.
            self.bar(client, seconds, now_s);
            return Ok(false);
        }
        self.record(client, seconds, now_s)?;
        Ok(true)
    }

    /// Take nothing more from `client` signed at or before `seconds`, here or
    /// after a restart. This needs no room in the nonce cache.
    pub(super) fn bar(&self, client: &str, seconds: u64, now_s: u64) {
        {
            let mut barred = lock(&self.barred);
            let last = barred.entry(client.to_owned()).or_default();
            *last = (*last).max(seconds);
        }
        if let Err(error) = self.record(client, seconds, now_s) {
            eprintln!("barged: cannot record a refused request: {error}");
        }
    }

    /// Persist that `client` has been heard at `seconds`, which is what holds
    /// its requests after a restart even if the clock has gone back.
    fn record(&self, client: &str, seconds: u64, now_s: u64) -> Result<()> {
        // Held across the write, so a request in the same second waits until
        // that second is on disk.
        let mut marks = lock(&self.marks);
        if marks
            .by_client
            .get(client)
            .is_none_or(|last| seconds > *last)
        {
            // Older seconds are outside the clock window anyway.
            marks
                .by_client
                .retain(|_, last| last.saturating_add(CLOCK_BEHIND_S) >= now_s);
            marks.by_client.insert(client.to_owned(), seconds);
        } else if !marks.unsaved {
            return Ok(());
        }
        let saved = self.state.save_replay_record(None, &marks.by_client);
        marks.unsaved = saved.is_err();
        saved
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

    fn serving(temp: &barge::testing::TempDir, started_s: u64) -> ReplayGuard {
        let state = Arc::new(DaemonState::open(temp.path(), None, 0).unwrap());
        let guard = ReplayGuard::open(state, started_s).unwrap();
        guard.begin().unwrap();
        guard
    }

    #[test]
    fn a_restarted_guard_holds_what_an_earlier_run_could_have_been_sent() {
        let temp = barge::testing::TempDir::new("barged-replay-hold").unwrap();
        let first = serving(&temp, 100);
        // There is no earlier run to hold for.
        assert!(first.predates_start("mac", 99));
        assert!(!first.predates_start("mac", 100));
        first.finish();
        // Restarted within the same second.
        let second = serving(&temp, 100);
        assert!(second.predates_start("mac", 100 + CLOCK_AHEAD_S));
        assert!(!second.predates_start("mac", 101 + CLOCK_AHEAD_S));
    }

    #[test]
    fn a_restart_without_a_clean_stop_holds_for_the_whole_window() {
        let temp = barge::testing::TempDir::new("barged-replay-unclean").unwrap();
        drop(serving(&temp, 100));
        let second = serving(&temp, 200);
        assert!(second.predates_start("mac", 200 + CLOCK_BEHIND_S));
        assert!(!second.predates_start("mac", 201 + CLOCK_BEHIND_S));
        // Stopped cleanly before then, the hold is still not cut short.
        second.finish();
        let third = serving(&temp, 210);
        assert!(third.predates_start("mac", 200 + CLOCK_BEHIND_S));
        assert!(!third.predates_start("mac", 201 + CLOCK_BEHIND_S));
    }

    #[test]
    fn a_request_refused_for_a_full_cache_is_never_taken_later() {
        let temp = barge::testing::TempDir::new("barged-replay-full").unwrap();
        let mut first = serving(&temp, 100);
        first.per_client = 1;
        assert!(first.admit("mac", "a", 100, 100).unwrap());
        assert!(!first.admit("mac", "b", 110, 110).unwrap());
        // The share is free again, and the refused request still is not taken.
        assert!(!first.seen("mac", "b", 161));
        assert!(first.predates_start("mac", 110));
        first.finish();
        assert!(serving(&temp, 104).predates_start("mac", 110));
    }

    /// Run `body` while nothing can be created, renamed or removed in the state
    /// directory.
    fn unwritable(temp: &barge::testing::TempDir, body: impl FnOnce()) {
        use std::os::unix::fs::PermissionsExt;
        let set = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(temp.path(), permissions).unwrap();
        };
        set(0o500);
        body();
        set(0o700);
    }

    #[test]
    fn a_stale_record_is_not_trusted_when_it_can_be_neither_written_nor_removed() {
        let temp = barge::testing::TempDir::new("barged-replay-stale").unwrap();
        let first = serving(&temp, 100);
        assert!(first.admit("mac", "a", 100, 100).unwrap());
        unwritable(&temp, || {
            first.bar("mac", 130, 100);
            assert!(first.predates_start("mac", 130));
            first.finish();
            // Nor does a daemon serve while it cannot mark the record.
            let state = Arc::new(DaemonState::open(temp.path(), None, 0).unwrap());
            assert!(ReplayGuard::open(state, 101).unwrap().begin().is_err());
        });
        assert!(serving(&temp, 102).predates_start("mac", 130));
    }

    #[test]
    fn nothing_is_taken_until_a_failed_write_succeeds() {
        let temp = barge::testing::TempDir::new("barged-replay-retry").unwrap();
        let first = serving(&temp, 100);
        assert!(first.admit("mac", "a", 100, 100).unwrap());
        unwritable(&temp, || {
            first.bar("mac", 130, 100);
            assert!(first.admit("deck", "b", 101, 101).is_err());
            assert!(first.admit("deck", "c", 101, 101).is_err());
        });
        // The next write carries the refusal with it.
        assert!(first.admit("deck", "d", 101, 101).unwrap());
        assert!(serving(&temp, 102).predates_start("mac", 130));
    }

    #[test]
    fn a_restarted_guard_remembers_each_clients_newest_second_if_its_clock_goes_back() {
        let temp = barge::testing::TempDir::new("barged-replay-back").unwrap();
        let first = serving(&temp, 1_000);
        assert!(first.admit("mac", "a", 1_000, 1_000).unwrap());
        assert!(first.admit("mac", "b", 990, 1_000).unwrap());
        first.finish();
        let second = serving(&temp, 500);
        assert!(second.predates_start("mac", 1_000));
        assert!(!second.predates_start("mac", 1_001));
        assert!(!second.predates_start("deck", 600));
        // A restart that saw no requests keeps the mark.
        second.finish();
        assert!(serving(&temp, 501).predates_start("mac", 1_000));
    }
}
