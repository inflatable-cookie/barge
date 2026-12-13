//! Desktop user presence: event-driven session helper (`barged presence`)
//! and presence-file reader for managed `barged`.
//!
//! In managed mode `barged` runs as a dedicated service account with no
//! access to the desktop user's session bus. The desktop user runs
//! `barged presence --output /run/barge-presence/<user>.json`, which watches
//! compositor idle watches, idle inhibitors and logind session/sleep signals
//! and writes a small `barge.presence/1` document only on state transitions and
//! periodic liveness heartbeats.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use barge::run::UserActivitySource;
use serde::{Deserialize, Serialize};

use crate::power::{
    Clock, ResumeReading, ResumeTracker, SystemClock, UserActivity, USER_ACTIVE_IDLE_THRESHOLD_MS,
};
use crate::{Error, Result};

mod watches;

const CONFIRM_IDLE_MS: u64 = 2_000;
const CONFIRM_SPAN: Duration = Duration::from_secs(3);

/// Schema identifier for presence files written by `barged presence`.
pub const PRESENCE_SCHEMA: &str = "barge.presence/1";

/// Liveness heartbeat interval: `barged presence` refreshes
/// `refreshed_at_unix_ms` at this interval even when the state has not flipped.
pub const PRESENCE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Source strings written into `barge.presence/1` documents.
pub const SOURCE_IDLE_MONITOR: &str = "idle_monitor";
pub const SOURCE_INHIBITOR: &str = "inhibitor";
pub const SOURCE_RESUME_GRACE: &str = "resume_grace";
pub const SOURCE_LOGIND: &str = "logind";

/// Presence state published in a `barge.presence/1` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceState {
    Active,
    Idle,
    Locked,
}

/// On-disk `barge.presence/1` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceDocument {
    pub schema: String,
    pub state: PresenceState,
    pub since_unix_ms: u64,
    pub refreshed_at_unix_ms: u64,
    pub source: String,
    /// The desktop's own idle-suspend timeout in seconds: `Some(0)` when the
    /// desktop never idle-suspends, `Some(n)` when it does after `n` seconds,
    /// and `None` when the helper could not read it. `barged` follows it for
    /// the idle hand-back (docs/knowledge/machines.md, "Keeping awake").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_suspend_after_s: Option<u64>,
}

/// Reads the desktop's own idle-suspend policy from the session it runs in.
pub trait DesktopPolicy: Send + Sync {
    /// The desktop's idle-suspend timeout in seconds, zero when it never
    /// idle-suspends, or `None` when the policy cannot be read.
    fn idle_suspend_after_s(&self) -> Option<u64>;
}

/// The desktop's idle-suspend policy, shared between the monitor that publishes
/// it and the thread that reads the desktop's settings. A state transition
/// never waits for a settings read.
#[derive(Debug, Clone, Default)]
pub struct DesktopPolicyCache(Arc<Mutex<Option<u64>>>);

impl DesktopPolicyCache {
    /// Remember the last readable timeout in seconds; zero means the desktop
    /// never idle-suspends. A failed read leaves the previous value in place.
    pub fn set(&self, seconds: u64) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(seconds);
    }

    /// The last readable timeout, or `None` when none has been read yet.
    pub fn get(&self) -> Option<u64> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Desktop session classification supplied by logind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// Active, unlocked graphical session (`x11` or `wayland`).
    ActiveGraphical,
    /// Graphical session with `LockedHint = true`.
    Locked,
    /// Inactive or non-graphical session.
    Inactive,
    /// Session properties could not be read.
    Unknown,
}

/// Clock seam providing both Unix wall timestamps and monotonic instants.
pub trait PresenceClock: Clock {
    /// Monotonic duration used to apply the post-resume grace rule.
    fn monotonic(&self) -> Option<Duration>;
}

/// Process-wide clock for `barged presence`.
#[derive(Debug)]
pub struct MonotonicSystemClock {
    start: Instant,
}

impl Default for MonotonicSystemClock {
    fn default() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Clock for MonotonicSystemClock {
    fn now_unix_ms(&self) -> u64 {
        SystemClock.now_unix_ms()
    }
}

impl PresenceClock for MonotonicSystemClock {
    fn monotonic(&self) -> Option<Duration> {
        #[cfg(target_os = "linux")]
        {
            let _ = self.start;
            crate::power::clock_time(libc::CLOCK_MONOTONIC)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Some(self.start.elapsed())
        }
    }
}

/// Desktop idle thresholds and optional input counter.
pub trait IdleSource: Send + Sync {
    /// Arm or verify the idle-threshold watch.
    fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()>;

    /// Current input idle time in milliseconds, when the counter is readable.
    fn idle_time_ms(&self) -> Option<u64>;

    /// Whether the source supplies threshold transitions without a counter.
    fn threshold_events_only(&self) -> bool {
        false
    }

    /// Whether short idle watches can detect gaps during activity confirmation.
    fn supports_activity_confirmation(&self) -> bool {
        true
    }

    /// Arm the watch for the next user-activity event.
    fn arm_user_active_watch(&self) -> Result<()>;
}

/// Idle inhibitors reported by the desktop or system.
pub trait InhibitorSource: Send + Sync {
    fn is_idle_inhibited(&self) -> bool;

    /// Re-query the providers when a periodic refresh is due.
    fn refresh_idle_inhibited(&self) -> bool {
        self.is_idle_inhibited()
    }
}

/// Events delivered to [`PresenceMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceEvent {
    /// The compositor's 5-minute idle threshold watch fired.
    IdleThresholdReached,
    /// The compositor's one-shot user-active watch fired.
    UserActive,
    /// Availability of the desktop idle monitor changed.
    IdleMonitorAvailable(bool),
    /// An idle inhibitor was added or removed.
    InhibitorChanged(bool),
    /// logind or desktop session state (`LockedHint`, `Active`, screen lock) changed.
    SessionChanged(SessionState),
    /// System emitted a sleep/wake notification (`starting = false` on wake).
    PrepareForSleep {
        starting: bool,
        monotonic: Option<Duration>,
    },
    /// Re-sample idle time and inhibitor state (used on platforms without an
    /// unprivileged user-active push signal).
    Refresh,
    /// The desktop's idle-suspend policy changed; publish it now rather than at
    /// the next heartbeat, because a hand-back may be waiting on it.
    PolicyChanged,
    /// Stop the helper loop cleanly.
    Stop,
}

/// What a desktop presence file says about the desk.
///
/// Distinct from [`UserActivity`] because the idle hand-back needs both the
/// classification and, when the desk is idle, the moment it became idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeskReading {
    /// A fresh presence file reports someone at the desk.
    Active,
    /// Every fresh presence file is idle or locked, since this moment.
    Idle { since_unix_ms: u64 },
    /// No usable presence file: missing, stale or unreadable.
    Unknown,
}

/// What the desk is doing and what its desktops would do about idle suspend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresenceReading {
    /// The desk state from the fresh presence files.
    pub desk: DeskReading,
    /// The least eager desktop idle-suspend timeout among fresh files: zero
    /// when a desktop never idle-suspends, `None` when none reports one.
    pub idle_suspend_after_s: Option<u64>,
}

/// A presence-file activity reading with the verbatim `source` string from
/// the presence file that determined it, for the machine-state `load` block's
/// additive `presence_source` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceActivity {
    /// The classified activity (`PresenceFile` source when known).
    pub activity: UserActivity,
    /// Verbatim `source` of the deciding presence file, when known.
    pub source: Option<String>,
}

/// Read all `<user>.json` files in `dir` and classify `user_active`, keeping
/// the deciding file's verbatim `source` string.
///
/// Any fresh file with `state == "active"` yields `Some(true)` with
/// `UserActivitySource::PresenceFile`. If at least one fresh file is present
/// and none are active (and no `.json` file is corrupt/unreadable), returns
/// `Some(false)` with `UserActivitySource::PresenceFile`. Missing directories,
/// empty directories, stale-only directories and unreadable files return
/// `Unknown` with no source. Among the deciding files (active files when any
/// are active, otherwise all fresh files), the source comes from the latest
/// transition, breaking ties by refresh time then source name.
pub fn read_presence_activity(dir: &Path, now_unix_ms: u64, max_age_s: u64) -> PresenceActivity {
    let Some(documents) = fresh_presence_documents(dir, now_unix_ms, max_age_s) else {
        return PresenceActivity {
            activity: UserActivity::unknown(),
            source: None,
        };
    };
    let active: Vec<&PresenceDocument> = documents
        .iter()
        .filter(|doc| doc.state == PresenceState::Active)
        .collect();
    if !active.is_empty() {
        return PresenceActivity {
            activity: UserActivity {
                user_active: Some(true),
                source: UserActivitySource::PresenceFile,
            },
            source: latest_source(&active),
        };
    }
    if documents.is_empty() {
        PresenceActivity {
            activity: UserActivity::unknown(),
            source: None,
        }
    } else {
        let all: Vec<&PresenceDocument> = documents.iter().collect();
        PresenceActivity {
            activity: UserActivity {
                user_active: Some(false),
                source: UserActivitySource::PresenceFile,
            },
            source: latest_source(&all),
        }
    }
}

/// Verbatim `source` of the latest-transition document, breaking ties by
/// refresh time then source name so multi-user desks report deterministically.
fn latest_source(documents: &[&PresenceDocument]) -> Option<String> {
    documents
        .iter()
        .max_by(|a, b| {
            (a.since_unix_ms, a.refreshed_at_unix_ms, &a.source).cmp(&(
                b.since_unix_ms,
                b.refreshed_at_unix_ms,
                &b.source,
            ))
        })
        .map(|doc| doc.source.clone())
}

/// Read all `<user>.json` files in `dir` and classify `user_active`.
///
/// Any fresh file with `state == "active"` yields `Some(true)` with
/// `UserActivitySource::PresenceFile`. If at least one fresh file is present
/// and none are active (and no `.json` file is corrupt/unreadable), returns
/// `Some(false)` with `UserActivitySource::PresenceFile`. Missing directories,
/// empty directories, stale-only directories and unreadable files return
/// `Unknown`.
pub fn read_presence_dir(dir: &Path, now_unix_ms: u64, max_age_s: u64) -> UserActivity {
    read_presence_activity(dir, now_unix_ms, max_age_s).activity
}

/// Read the desk reading from every fresh `<user>.json` file in `dir`.
///
/// An active file means someone is at the desk. Otherwise the desk is idle
/// since the latest transition among the fresh files, so a user who has only
/// just gone idle still restarts the wait. Missing, empty and stale-only
/// directories return `Unknown`, which never counts as idle. The desktop policy
/// is the least eager one reported, because the machine should stay awake when
/// any seated desktop would never idle-suspend.
pub fn read_presence_desk(dir: &Path, now_unix_ms: u64, max_age_s: u64) -> PresenceReading {
    let Some(documents) = fresh_presence_documents(dir, now_unix_ms, max_age_s) else {
        return PresenceReading {
            desk: DeskReading::Unknown,
            idle_suspend_after_s: None,
        };
    };
    let desk = if documents
        .iter()
        .any(|doc| doc.state == PresenceState::Active)
    {
        DeskReading::Active
    } else {
        match documents.iter().map(|doc| doc.since_unix_ms).max() {
            Some(since_unix_ms) => DeskReading::Idle { since_unix_ms },
            None => DeskReading::Unknown,
        }
    };
    PresenceReading {
        desk,
        idle_suspend_after_s: least_eager_policy(&documents),
    }
}

/// The least eager desktop idle-suspend timeout among `documents`.
///
/// A desktop that never idle-suspends reports zero, which outranks any finite
/// timeout: the machine stays awake when any seated desktop would.
fn least_eager_policy(documents: &[PresenceDocument]) -> Option<u64> {
    let never = u64::MAX;
    documents
        .iter()
        .filter_map(|doc| doc.idle_suspend_after_s)
        .map(|seconds| if seconds == 0 { never } else { seconds })
        .max()
        .map(|seconds| if seconds == never { 0 } else { seconds })
}

/// Fresh presence documents in `dir`, or `None` when the directory or one of
/// its presence files could not be read.
fn fresh_presence_documents(
    dir: &Path,
    now_unix_ms: u64,
    max_age_s: u64,
) -> Option<Vec<PresenceDocument>> {
    let entries = fs::read_dir(dir).ok()?;
    let max_age_ms = max_age_s.saturating_mul(1000);
    let mut documents = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        if !entry.file_type().ok()?.is_file() {
            continue;
        }
        let doc = read_presence_file(&entry.path()).ok()?;
        if now_unix_ms.saturating_sub(doc.refreshed_at_unix_ms) > max_age_ms {
            continue;
        }
        documents.push(doc);
    }
    Some(documents)
}

fn read_presence_file(path: &Path) -> Result<PresenceDocument> {
    let bytes = fs::read(path)
        .map_err(|e| Error::new(format!("cannot read presence file {}: {e}", path.display())))?;
    let doc: PresenceDocument = serde_json::from_slice(&bytes).map_err(|e| {
        Error::new(format!(
            "cannot parse presence file {}: {e}",
            path.display()
        ))
    })?;
    if doc.schema != PRESENCE_SCHEMA {
        return Err(Error::new(format!(
            "presence file {} has schema {}, not {PRESENCE_SCHEMA}",
            path.display(),
            doc.schema
        )));
    }
    if doc.source.trim().is_empty() {
        return Err(Error::new(format!(
            "presence file {} has empty source",
            path.display()
        )));
    }
    Ok(doc)
}

/// Write `document` atomically via a hidden sibling temp file and rename.
///
/// The file mode is set to `0o644` so a `barged` service account in the shared
/// `1770` directory's group can read `<user>.json` regardless of umask or
/// file GID.
pub fn write_presence_atomic(path: &Path, document: &PresenceDocument) -> Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut bytes = serde_json::to_vec_pretty(document)
        .map_err(|e| Error::new(format!("cannot encode presence document: {e}")))?;
    bytes.push(b'\n');

    let suffix = barge_machine::auth::hex(
        &barge_machine::auth::random(8)
            .map_err(|e| Error::new(format!("cannot generate temp presence name: {e}")))?,
    );
    let temp = parent.join(format!(".tmp-{suffix}"));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temp)?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| {
        Error::new(format!(
            "cannot write presence file {}: {e}",
            path.display()
        ))
    })
}

fn remove_presence_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::new(format!(
            "cannot remove presence file {}: {e}",
            path.display()
        ))),
    }
}

/// Stateful event-driven presence monitor that writes `output` only on
/// state transitions and liveness heartbeats.
pub struct PresenceMonitor {
    output: PathBuf,
    idle: Option<Arc<dyn IdleSource>>,
    inhibitors: Arc<dyn InhibitorSource>,
    logind_idle_hint: Option<bool>,
    clock: Arc<dyn PresenceClock>,
    heartbeat_interval: Duration,
    refresh_interval: Option<Duration>,
    session: SessionState,
    idle_monitor_available: bool,
    input_active: Option<bool>,
    /// Pending activity confirmation: the monotonic instant it started, the
    /// Unix instant a confirmed active reading reports as `since`, and
    /// whether any input has been seen since it started. A wake starts
    /// unconfirmed with no input seen; an ordinary confirmation starts on
    /// input, so it always has input seen.
    confirmation: Option<(Duration, u64, bool)>,
    confirmed_since: Option<u64>,
    inhibited: bool,
    in_resume_grace: bool,
    resume: ResumeTracker,
    latest_source: Option<&'static str>,
    published: Option<PresenceDocument>,
    policy_cache: DesktopPolicyCache,
}

impl std::fmt::Debug for PresenceMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresenceMonitor")
            .field("output", &self.output)
            .field("session", &self.session)
            .field("idle_monitor_available", &self.idle_monitor_available)
            .field("input_active", &self.input_active)
            .field("inhibited", &self.inhibited)
            .field("in_resume_grace", &self.in_resume_grace)
            .field("latest_source", &self.latest_source)
            .field("published", &self.published)
            .finish_non_exhaustive()
    }
}

impl PresenceMonitor {
    /// Create a monitor writing to `output`.
    pub fn new(
        output: impl Into<PathBuf>,
        idle: Option<Arc<dyn IdleSource>>,
        inhibitors: Arc<dyn InhibitorSource>,
        clock: Arc<dyn PresenceClock>,
    ) -> Self {
        Self {
            output: output.into(),
            idle,
            inhibitors,
            logind_idle_hint: None,
            clock,
            heartbeat_interval: PRESENCE_HEARTBEAT_INTERVAL,
            refresh_interval: None,
            session: SessionState::Unknown,
            idle_monitor_available: false,
            input_active: None,
            confirmation: None,
            confirmed_since: None,
            inhibited: false,
            in_resume_grace: false,
            resume: ResumeTracker::default(),
            latest_source: None,
            published: None,
            policy_cache: DesktopPolicyCache::default(),
        }
    }

    /// Publish the desktop's own idle-suspend policy with every write, so
    /// `barged` can follow it instead of guessing. The value comes from the
    /// cache another thread fills; the event loop never blocks on a settings
    /// read.
    pub fn with_desktop_policy(mut self, cache: DesktopPolicyCache) -> Self {
        self.policy_cache = cache;
        self
    }

    /// Override the liveness heartbeat interval (tests use shorter durations
    /// with a fake clock).
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    /// Cap the wait interval when the active desktop session is idle or
    /// inhibited on platforms without a user-active push signal (macOS).
    pub fn with_refresh_interval(mut self, interval: Option<Duration>) -> Self {
        self.refresh_interval = interval;
        self
    }

    /// Sample initial desktop and session state and write the initial presence
    /// file when the state is known.
    pub fn init(&mut self, initial_session: SessionState) -> Result<()> {
        self.session = initial_session;
        self.inhibited = self.inhibitors.is_idle_inhibited();
        self.arm_and_refresh_idle();
        self.sync_file()
    }

    /// Apply one event from a watch or test injector, writing only if
    /// the presence state changed.
    pub fn handle_event(&mut self, event: PresenceEvent) -> Result<()> {
        match event {
            PresenceEvent::IdleThresholdReached | PresenceEvent::UserActive => {
                let idled = event == PresenceEvent::IdleThresholdReached;
                self.apply_idle_event(idled);
            }
            PresenceEvent::IdleMonitorAvailable(available) => {
                if available {
                    self.arm_and_refresh_idle();
                } else {
                    self.invalidate_idle();
                }
            }
            PresenceEvent::InhibitorChanged(inhibited) => {
                self.inhibited = inhibited;
                if inhibited {
                    self.cancel_confirmation_as_active();
                }
            }
            PresenceEvent::SessionChanged(next_session) => {
                let entered_active_graphical = self.session != SessionState::ActiveGraphical
                    && next_session == SessionState::ActiveGraphical;
                self.session = next_session;
                if next_session != SessionState::ActiveGraphical {
                    self.cancel_confirmation_as_active();
                }
                if entered_active_graphical {
                    if !self.threshold_events_only() {
                        self.input_active = None;
                    }
                    self.inhibited = self.inhibitors.is_idle_inhibited();
                    if self.idle_monitor_available {
                        self.refresh_from_idle_query();
                    }
                }
            }
            PresenceEvent::PrepareForSleep {
                starting,
                monotonic,
            } => {
                self.cancel_confirmation_as_active();
                self.resume.observe_prepare_for_sleep(starting, monotonic);
                if !starting {
                    if monotonic.is_none() {
                        self.input_active = None;
                        self.in_resume_grace = false;
                    } else if self.threshold_events_only() {
                        // The wake itself may be a Wake-on-LAN with nobody
                        // at the desk, so it runs the activity confirmation
                        // instead of assuming the desk is active. Sources
                        // that cannot confirm keep the immediate active
                        // reading below.
                        if !self.begin_resume_confirmation() {
                            // A new notification starts non-idle and observes
                            // the shorter first threshold. Only a counter
                            // can prove the wake itself had no input.
                            self.enter_active();
                        }
                    } else if self.idle_monitor_available {
                        // No input can have followed the notice, so the resume is proven.
                        self.enter_idle(true);
                    }
                }
            }
            PresenceEvent::Refresh => {
                self.inhibited = self.inhibitors.refresh_idle_inhibited();
                if self.inhibited {
                    self.cancel_confirmation_as_active();
                }
                if self.session == SessionState::ActiveGraphical && self.idle_monitor_available {
                    self.refresh_from_idle_query();
                }
            }
            PresenceEvent::PolicyChanged => self.publish_desktop_policy()?,
            PresenceEvent::Stop => return Ok(()),
        }
        self.sync_file()
    }

    /// Rewrite the current document with the freshly cached desktop policy.
    /// Nothing is written when the policy did not change.
    fn publish_desktop_policy(&mut self) -> Result<()> {
        let Some(current) = self.published.as_ref() else {
            return Ok(());
        };
        let policy = self.policy_cache.get();
        if current.idle_suspend_after_s == policy {
            return Ok(());
        }
        let doc = PresenceDocument {
            refreshed_at_unix_ms: self.clock.now_unix_ms(),
            idle_suspend_after_s: policy,
            ..current.clone()
        };
        write_presence_atomic(&self.output, &doc)?;
        self.published = Some(doc);
        Ok(())
    }

    /// Refresh `refreshed_at_unix_ms` (and flush any in-memory source change)
    /// when at least `heartbeat_interval` has elapsed since the last write.
    pub fn tick_heartbeat(&mut self) -> Result<()> {
        let Some(current) = self.published.as_mut() else {
            return Ok(());
        };
        let now = self.clock.now_unix_ms();
        let interval_ms = u64::try_from(self.heartbeat_interval.as_millis()).unwrap_or(u64::MAX);
        if now.saturating_sub(current.refreshed_at_unix_ms) >= interval_ms {
            current.refreshed_at_unix_ms = now;
            if let Some(source) = self.latest_source {
                current.source = source.to_string();
            }
            current.idle_suspend_after_s = self.policy_cache.get();
            write_presence_atomic(&self.output, current)?;
        }
        Ok(())
    }

    /// Time remaining until the next liveness heartbeat.
    pub fn next_heartbeat_wait(&self) -> Duration {
        let Some(current) = self.published.as_ref() else {
            return self.heartbeat_interval;
        };
        let elapsed_ms = self
            .clock
            .now_unix_ms()
            .saturating_sub(current.refreshed_at_unix_ms);
        self.heartbeat_interval
            .saturating_sub(Duration::from_millis(elapsed_ms))
    }

    /// Remove the presence file on clean exit so `barged` immediately observes
    /// unknown instead of waiting for `max_age_s`.
    pub fn cleanup(&mut self) -> Result<()> {
        self.published = None;
        self.latest_source = None;
        remove_presence_file(&self.output)
    }

    /// Block on `rx`, waking on events, the heartbeat deadline, or (when
    /// configured on platforms without user-active push watches) the next
    /// idle/refresh deadline.
    pub fn run_loop(&mut self, rx: &mpsc::Receiver<PresenceEvent>) -> Result<()> {
        loop {
            let (wait, refresh_on_timeout) = self.next_wait();
            match rx.recv_timeout(wait) {
                Ok(PresenceEvent::Stop) => break,
                Ok(event) => self.handle_event(event)?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.finish_confirmation();
                    self.sync_file()?;
                    if refresh_on_timeout {
                        self.handle_event(PresenceEvent::Refresh)?;
                    }
                    self.tick_heartbeat()?;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.cleanup()
    }

    /// Last written presence document, if any.
    pub fn published(&self) -> Option<&PresenceDocument> {
        self.published.as_ref()
    }

    fn next_wait(&self) -> (Duration, bool) {
        let heartbeat = self.next_heartbeat_wait();
        if let Some((started, _, _)) = self.confirmation {
            let remaining = self.clock.monotonic().map_or(Duration::ZERO, |now| {
                CONFIRM_SPAN.saturating_sub(now.saturating_sub(started))
            });
            if remaining <= heartbeat {
                return (remaining, false);
            }
        }
        let Some(refresh_cap) = self.refresh_interval else {
            return (heartbeat, false);
        };
        if self.session != SessionState::ActiveGraphical || !self.idle_monitor_available {
            return (heartbeat, false);
        }
        let target = if self.input_active == Some(true) && !self.inhibited {
            let remaining_ms = self
                .idle
                .as_ref()
                .and_then(|idle| idle.idle_time_ms())
                .map_or(0, |idle| self.idle_threshold_ms().saturating_sub(idle));
            Duration::from_millis(remaining_ms).max(Duration::from_secs(1))
        } else {
            refresh_cap
        };
        if target < heartbeat {
            (target, true)
        } else {
            (heartbeat, true)
        }
    }

    #[cfg(target_os = "linux")]
    fn replace_idle_source(&mut self, idle: Option<Arc<dyn IdleSource>>) -> Result<()> {
        self.idle = idle;
        self.invalidate_idle();
        self.arm_and_refresh_idle();
        self.sync_file()
    }

    #[cfg(target_os = "linux")]
    fn update_logind(&mut self, session: SessionState, idle_hint: Option<bool>) -> Result<()> {
        self.logind_idle_hint = idle_hint;
        self.handle_event(PresenceEvent::SessionChanged(session))
    }

    fn invalidate_idle(&mut self) {
        self.confirmation = None;
        self.confirmed_since = None;
        self.idle_monitor_available = false;
        self.input_active = None;
        self.in_resume_grace = false;
    }

    fn threshold_events_only(&self) -> bool {
        self.idle
            .as_ref()
            .is_some_and(|idle| idle.threshold_events_only())
    }

    fn arm_and_refresh_idle(&mut self) {
        let Some(idle) = self.idle.as_ref() else {
            return;
        };
        if idle.arm_idle_watch(self.idle_threshold_ms()).is_err() {
            self.invalidate_idle();
        } else if idle.threshold_events_only() {
            self.idle_monitor_available = true;
            // A newly created notification starts in the non-idle state.
            self.input_active = Some(true);
        } else {
            self.refresh_from_idle_query();
        }
    }

    fn refresh_from_idle_query(&mut self) {
        if self.threshold_events_only() {
            return;
        }
        let Some(idle_ms) = self.idle.as_ref().and_then(|idle| idle.idle_time_ms()) else {
            self.invalidate_idle();
            return;
        };
        self.idle_monitor_available = true;
        self.apply_idle_reading(idle_ms);
    }

    fn apply_idle_event(&mut self, idled: bool) {
        let Some(idle) = self.idle.clone() else {
            return;
        };
        if self.confirmation.is_some() {
            if idled {
                self.reject_confirmation();
            } else if let Some((_, _, saw_input)) = self.confirmation.as_mut() {
                *saw_input = true;
            }
            return;
        }
        if !idled && self.begin_confirmation() {
            return;
        }
        if idle.threshold_events_only() {
            self.resume.threshold_transition(idled);
            if idled {
                self.enter_idle(false);
            } else {
                self.enter_active();
            }
        } else if let Some(idle_ms) = idle.idle_time_ms() {
            self.apply_idle_reading(idle_ms);
        } else {
            self.invalidate_idle();
        }
    }

    fn begin_confirmation(&mut self) -> bool {
        if self.input_active != Some(false)
            || self.in_resume_grace
            || self.session != SessionState::ActiveGraphical
            || self.inhibited
            || !self
                .idle
                .as_ref()
                .is_some_and(|idle| idle.supports_activity_confirmation())
        {
            return false;
        }
        let Some(now) = self.clock.monotonic() else {
            return false;
        };
        self.confirmation = Some((now, self.clock.now_unix_ms(), true));
        if self
            .idle
            .as_ref()
            .is_some_and(|idle| idle.arm_idle_watch(CONFIRM_IDLE_MS).is_err())
        {
            self.invalidate_idle();
        }
        true
    }

    /// Start the activity confirmation for a wake on a threshold-events-only
    /// source instead of assuming the desk is active: the wake itself may be
    /// a Wake-on-LAN with nobody at the desk, and the seat's own idle
    /// notification is the only evidence. Returns false when confirmation
    /// cannot run, keeping today's immediate active reading.
    ///
    /// The desk reads idle while the confirmation runs. A short idle gap
    /// rejects it back to idle, as does a confirm span with no input at all;
    /// input through the whole span publishes active with `since` at the
    /// resume.
    fn begin_resume_confirmation(&mut self) -> bool {
        if self.session != SessionState::ActiveGraphical
            || self.inhibited
            || !self
                .idle
                .as_ref()
                .is_some_and(|idle| idle.supports_activity_confirmation())
        {
            return false;
        }
        let Some(now) = self.clock.monotonic() else {
            return false;
        };
        self.input_active = Some(false);
        self.in_resume_grace = false;
        self.confirmation = Some((now, self.clock.now_unix_ms(), false));
        if self
            .idle
            .as_ref()
            .is_some_and(|idle| idle.arm_idle_watch(CONFIRM_IDLE_MS).is_err())
        {
            self.invalidate_idle();
        }
        true
    }

    fn cancel_confirmation_as_active(&mut self) {
        if self.confirmation.take().is_some() {
            self.enter_active();
        }
    }

    fn reject_confirmation(&mut self) {
        self.confirmation = None;
        // Wayland needs the idled short notification to receive the next resumed event.
        if !self.threshold_events_only()
            && self
                .idle
                .as_ref()
                .is_some_and(|idle| idle.arm_idle_watch(self.idle_threshold_ms()).is_err())
        {
            self.invalidate_idle();
            return;
        }
        self.enter_idle(false);
    }

    fn finish_confirmation(&mut self) {
        let Some((started, since, saw_input)) = self.confirmation else {
            return;
        };
        let Some(now) = self.clock.monotonic() else {
            self.reject_confirmation();
            return;
        };
        if now.saturating_sub(started) < CONFIRM_SPAN {
            return;
        }
        if !saw_input {
            // No input at all since the resume: the wake had nobody at the
            // desk. An ordinary confirmation always starts on input, so
            // this only rejects a wake confirmation.
            self.reject_confirmation();
            return;
        }
        if !self.threshold_events_only() {
            match self.idle.as_ref().and_then(|idle| idle.idle_time_ms()) {
                Some(ms) if ms < CONFIRM_IDLE_MS => {}
                Some(_) => {
                    self.reject_confirmation();
                    return;
                }
                None => {
                    self.invalidate_idle();
                    return;
                }
            }
        }
        self.confirmation = None;
        self.resume.threshold_transition(false);
        self.confirmed_since = Some(since);
        self.enter_active();
    }

    /// The idle threshold for the next idle transition: the post-resume bound
    /// while a resume awaits its first idle transition, otherwise five minutes.
    fn idle_threshold_ms(&self) -> u64 {
        self.resume.idle_threshold_ms()
    }

    /// Advance the post-resume sequence with one reading of the idle counter
    /// and apply what it says: proven resume is idle at once, a resume still
    /// awaiting its first idle transition is active until that transition, and
    /// otherwise the five-minute rule applies.
    fn apply_idle_reading(&mut self, idle_ms: u64) {
        if self.confirmation.is_some() {
            if idle_ms >= CONFIRM_IDLE_MS {
                self.reject_confirmation();
            }
            return;
        }
        let reading = match self.clock.monotonic() {
            Some(now) => self.resume.reading(now, idle_ms),
            None => ResumeReading::Unknown,
        };
        match reading {
            ResumeReading::Unknown => {
                self.input_active = None;
                self.in_resume_grace = false;
            }
            ResumeReading::Proven => self.enter_idle(true),
            ResumeReading::Idle => self.enter_idle(false),
            ResumeReading::AwaitingIdle => self.enter_active(),
            ResumeReading::Ordinary => {
                if idle_ms < USER_ACTIVE_IDLE_THRESHOLD_MS && self.begin_confirmation() {
                    return;
                }
                if idle_ms >= USER_ACTIVE_IDLE_THRESHOLD_MS {
                    self.enter_idle(false);
                } else {
                    self.enter_active();
                }
            }
        }
    }

    /// Record idle and watch for the next user input.
    fn enter_idle(&mut self, resume_grace: bool) {
        self.input_active = Some(false);
        self.in_resume_grace = resume_grace;
        if self
            .idle
            .as_ref()
            .is_some_and(|idle| idle.arm_user_active_watch().is_err())
        {
            self.invalidate_idle();
        }
    }

    /// Record activity and hold the idle watch at the current threshold. Holding
    /// an unchanged threshold is a no-op, so repeated reads register nothing new.
    fn enter_active(&mut self) {
        self.input_active = Some(true);
        self.in_resume_grace = false;
        if self
            .idle
            .as_ref()
            .is_some_and(|idle| idle.arm_idle_watch(self.idle_threshold_ms()).is_err())
        {
            self.invalidate_idle();
        }
    }

    fn desired_presence(&self) -> Option<(PresenceState, &'static str)> {
        match self.session {
            SessionState::Locked => Some((PresenceState::Locked, SOURCE_LOGIND)),
            SessionState::Inactive => Some((PresenceState::Idle, SOURCE_LOGIND)),
            SessionState::Unknown => None,
            SessionState::ActiveGraphical => {
                if self.inhibited {
                    return Some((PresenceState::Active, SOURCE_INHIBITOR));
                }
                if self.idle.is_none() {
                    return self.logind_idle_hint.map(|idle| {
                        let state = if idle {
                            PresenceState::Idle
                        } else {
                            PresenceState::Active
                        };
                        (state, SOURCE_LOGIND)
                    });
                }
                if !self.idle_monitor_available {
                    return None;
                }
                match self.input_active {
                    Some(true) => Some((PresenceState::Active, SOURCE_IDLE_MONITOR)),
                    Some(false) => {
                        let source = if self.in_resume_grace {
                            SOURCE_RESUME_GRACE
                        } else {
                            SOURCE_IDLE_MONITOR
                        };
                        Some((PresenceState::Idle, source))
                    }
                    None => None,
                }
            }
        }
    }

    fn sync_file(&mut self) -> Result<()> {
        let Some((state, source)) = self.desired_presence() else {
            self.latest_source = None;
            if self.published.is_some() {
                self.cleanup()?;
            }
            return Ok(());
        };
        self.latest_source = Some(source);
        if self
            .published
            .as_ref()
            .is_some_and(|doc| doc.state == state)
        {
            return Ok(());
        }
        let now = self.clock.now_unix_ms();
        let doc = PresenceDocument {
            schema: PRESENCE_SCHEMA.to_string(),
            state,
            since_unix_ms: if state == PresenceState::Active && source == SOURCE_IDLE_MONITOR {
                self.confirmed_since.take().unwrap_or(now)
            } else {
                self.confirmed_since = None;
                now
            },
            refreshed_at_unix_ms: now,
            source: source.to_string(),
            idle_suspend_after_s: self.policy_cache.get(),
        };
        write_presence_atomic(&self.output, &doc)?;
        self.published = Some(doc);
        Ok(())
    }
}

/// Run `barged presence --output <path>` on this platform until `stop_rx`
/// triggers or the event source disconnects.
#[cfg(target_os = "linux")]
pub fn run_presence_helper(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
    linux::run(output, stop_rx)
}

/// Run `barged presence --output <path>` in the desktop user's macOS GUI
/// session until `stop_rx` triggers.
#[cfg(target_os = "macos")]
pub fn run_presence_helper(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
    macos::run(output, stop_rx)
}

/// Other platforms are not supported.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn run_presence_helper(_output: &Path, _stop_rx: mpsc::Receiver<()>) -> Result<()> {
    Err(Error::new(format!(
        "barged presence helper requires Linux or macOS; {} is not supported",
        std::env::consts::OS
    )))
}

/// The desktop idle-suspend policy reader for this platform: GNOME's AC
/// type and timeout through `gsettings`, or `None` where there is none.
pub fn desktop_idle_policy() -> Option<Arc<dyn DesktopPolicy>> {
    #[cfg(target_os = "linux")]
    {
        Some(Arc::new(linux::GsettingsIdlePolicy))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(test)]
mod tests;
