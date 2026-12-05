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
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use barge::run::UserActivitySource;
use serde::{Deserialize, Serialize};

use crate::power::{
    Clock, ResumeReading, ResumeTracker, SystemClock, UserActivity, USER_ACTIVE_IDLE_THRESHOLD_MS,
};
use crate::{Error, Result};

mod watches;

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

/// Desktop-specific idle and inhibitor source behind one small trait so other
/// desktops (KDE, wlroots, X11, macOS) can be added without changing the presence
/// file format or core state machine.
pub trait PresenceSource: Send + Sync {
    /// Arm or verify the idle-threshold watch (for example Mutter's
    /// `AddIdleWatch`). If this fails, the monitor falls back to logind or
    /// session lock state even when `idle_time_ms` can still be queried.
    fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()>;

    /// Current input idle time in milliseconds, or `None` when the desktop idle
    /// monitor is unavailable (falling back to logind per barge#176).
    fn idle_time_ms(&self) -> Option<u64>;

    /// Arm the one-shot watch for the next user-input activity event.
    fn arm_user_active_watch(&self) -> Result<()>;

    /// Whether an active idle inhibitor (desktop session manager, user
    /// logind `idle` block inhibitor, or macOS display assertion) is held.
    fn is_idle_inhibited(&self) -> bool;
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
    /// Stop the helper loop cleanly.
    Stop,
}

/// Read all `<user>.json` files in `dir` and classify `user_active`.
///
/// Any fresh file with `state == "active"` yields `Some(true)` with
/// `UserActivitySource::PresenceFile`. If at least one fresh file is present
/// and none are active (and no `.json` file is corrupt/unreadable), returns
/// `Some(false)` with `UserActivitySource::PresenceFile`. Missing directories,
/// empty directories, and stale-only directories return `Unknown`.
pub fn read_presence_dir(dir: &Path, now_unix_ms: u64, max_age_s: u64) -> UserActivity {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return UserActivity::unknown(),
    };
    let max_age_ms = max_age_s.saturating_mul(1000);
    let mut saw_fresh_inactive = false;
    let mut saw_unreadable = false;

    for entry in entries {
        let Ok(entry) = entry else {
            saw_unreadable = true;
            continue;
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            saw_unreadable = true;
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        match read_presence_file(&entry.path()) {
            Ok(doc) => {
                if now_unix_ms.saturating_sub(doc.refreshed_at_unix_ms) > max_age_ms {
                    continue;
                }
                match doc.state {
                    PresenceState::Active => {
                        return UserActivity {
                            user_active: Some(true),
                            source: UserActivitySource::PresenceFile,
                        };
                    }
                    PresenceState::Idle | PresenceState::Locked => {
                        saw_fresh_inactive = true;
                    }
                }
            }
            Err(_) => {
                saw_unreadable = true;
            }
        }
    }

    if saw_unreadable {
        UserActivity::unknown()
    } else if saw_fresh_inactive {
        UserActivity {
            user_active: Some(false),
            source: UserActivitySource::PresenceFile,
        }
    } else {
        UserActivity::unknown()
    }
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

/// Stateful event-driven presence monitor that writes `output` only on
/// state transitions and liveness heartbeats.
pub struct PresenceMonitor {
    output: PathBuf,
    source: Arc<dyn PresenceSource>,
    clock: Arc<dyn PresenceClock>,
    heartbeat_interval: Duration,
    refresh_interval: Option<Duration>,
    session: SessionState,
    idle_monitor_available: bool,
    input_active: Option<bool>,
    inhibited: bool,
    in_resume_grace: bool,
    resume: ResumeTracker,
    latest_source: Option<&'static str>,
    published: Option<PresenceDocument>,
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
        source: Arc<dyn PresenceSource>,
        clock: Arc<dyn PresenceClock>,
    ) -> Self {
        Self {
            output: output.into(),
            source,
            clock,
            heartbeat_interval: PRESENCE_HEARTBEAT_INTERVAL,
            refresh_interval: None,
            session: SessionState::Unknown,
            idle_monitor_available: false,
            input_active: None,
            inhibited: false,
            in_resume_grace: false,
            resume: ResumeTracker::default(),
            latest_source: None,
            published: None,
        }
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
        self.inhibited = self.source.is_idle_inhibited();
        self.arm_and_refresh_idle();
        self.sync_file()
    }

    /// Apply one event from a watch or test injector, writing only if
    /// the presence state changed.
    pub fn handle_event(&mut self, event: PresenceEvent) -> Result<()> {
        match event {
            PresenceEvent::IdleThresholdReached => {
                self.idle_monitor_available = true;
                // The watch fired at its threshold; read the counter so the
                // post-resume sequence advances with the same reading.
                let idle_ms = self
                    .source
                    .idle_time_ms()
                    .unwrap_or_else(|| self.idle_threshold_ms());
                self.apply_idle_reading(idle_ms);
            }
            PresenceEvent::UserActive => {
                self.idle_monitor_available = true;
                // The watch fires on a reset at this instant, so an unreadable
                // counter reads as zero.
                let idle_ms = self.source.idle_time_ms().unwrap_or(0);
                self.apply_idle_reading(idle_ms);
            }
            PresenceEvent::IdleMonitorAvailable(available) => {
                if available {
                    self.arm_and_refresh_idle();
                } else {
                    self.idle_monitor_available = false;
                    self.input_active = None;
                    self.in_resume_grace = false;
                }
            }
            PresenceEvent::InhibitorChanged(inhibited) => {
                self.inhibited = inhibited;
            }
            PresenceEvent::SessionChanged(next_session) => {
                let entered_active_graphical = self.session != SessionState::ActiveGraphical
                    && next_session == SessionState::ActiveGraphical;
                self.session = next_session;
                if entered_active_graphical {
                    self.inhibited = self.source.is_idle_inhibited();
                    if self.idle_monitor_available {
                        self.refresh_from_idle_query();
                    }
                }
            }
            PresenceEvent::PrepareForSleep {
                starting,
                monotonic,
            } => {
                self.resume.observe_prepare_for_sleep(starting, monotonic);
                if !starting {
                    if monotonic.is_none() {
                        self.input_active = None;
                        self.in_resume_grace = false;
                    } else if self.idle_monitor_available {
                        // No input can have followed the notice, so the resume is proven.
                        self.enter_idle(true);
                    }
                }
            }
            PresenceEvent::Refresh => {
                self.inhibited = self.source.is_idle_inhibited();
                if self.session == SessionState::ActiveGraphical && self.idle_monitor_available {
                    self.refresh_from_idle_query();
                }
            }
            PresenceEvent::Stop => return Ok(()),
        }
        self.sync_file()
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
        match fs::remove_file(&self.output) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::new(format!(
                "cannot remove presence file {}: {e}",
                self.output.display()
            ))),
        }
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
        let Some(refresh_cap) = self.refresh_interval else {
            return (heartbeat, false);
        };
        if self.session != SessionState::ActiveGraphical || !self.idle_monitor_available {
            return (heartbeat, false);
        }
        let target = if self.input_active == Some(true) && !self.inhibited {
            let remaining_ms = self
                .source
                .idle_time_ms()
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

    fn arm_and_refresh_idle(&mut self) {
        if self
            .source
            .arm_idle_watch(self.idle_threshold_ms())
            .is_err()
        {
            self.idle_monitor_available = false;
            self.input_active = None;
            self.in_resume_grace = false;
            return;
        }
        self.refresh_from_idle_query();
    }

    fn refresh_from_idle_query(&mut self) {
        let Some(idle_ms) = self.source.idle_time_ms() else {
            self.idle_monitor_available = false;
            self.input_active = None;
            self.in_resume_grace = false;
            return;
        };
        self.idle_monitor_available = true;
        self.apply_idle_reading(idle_ms);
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
        if self.source.arm_user_active_watch().is_err() {
            self.idle_monitor_available = false;
            self.input_active = None;
            self.in_resume_grace = false;
        }
    }

    /// Record activity and hold the idle watch at the current threshold. Holding
    /// an unchanged threshold is a no-op, so repeated reads register nothing new.
    fn enter_active(&mut self) {
        self.input_active = Some(true);
        self.in_resume_grace = false;
        if self
            .source
            .arm_idle_watch(self.idle_threshold_ms())
            .is_err()
        {
            self.idle_monitor_available = false;
            self.input_active = None;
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
            since_unix_ms: now,
            refreshed_at_unix_ms: now,
            source: source.to_string(),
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

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;

    use futures_lite::future::block_on;
    use futures_lite::StreamExt;
    use zbus::wire::{OwnedObjectPath, OwnedVariant};
    use zbus::{Connection, MatchRule, MessageStream};

    use super::watches::{WatchBus, WatchRegistry};
    use super::{
        MonotonicSystemClock, PresenceClock, PresenceEvent, PresenceMonitor, PresenceSource,
        SessionState,
    };
    use crate::power::clock_time;
    use crate::{Error, Result};

    const MUTTER_IDLE_BUS: &str = "org.gnome.Mutter.IdleMonitor";
    const MUTTER_IDLE_PATH: &str = "/org/gnome/Mutter/IdleMonitor/Core";
    const MUTTER_IDLE_IFACE: &str = "org.gnome.Mutter.IdleMonitor";
    const SESSION_MANAGER_BUS: &str = "org.gnome.SessionManager";
    const SESSION_MANAGER_PATH: &str = "/org/gnome/SessionManager";
    const SESSION_MANAGER_IFACE: &str = "org.gnome.SessionManager";
    const SESSION_MANAGER_INHIBIT_IDLE: u32 = 8;
    const LOGIND_BUS: &str = "org.freedesktop.login1";
    const LOGIND_PATH: &str = "/org/freedesktop/login1";
    const LOGIND_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
    const LOGIND_SESSION_IFACE: &str = "org.freedesktop.login1.Session";
    const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

    struct LinuxPresenceSource {
        session_conn: Connection,
        system_conn: Connection,
        own_uid: u32,
        watches: Mutex<WatchRegistry>,
    }

    /// Mutter's `IdleMonitor` calls on the helper's session connection.
    struct MutterWatches<'a>(&'a Connection);

    impl WatchBus for MutterWatches<'_> {
        fn add_idle_watch(&self, threshold_ms: u64) -> Result<u32> {
            let reply = block_on(self.0.call_method(
                Some(MUTTER_IDLE_BUS),
                MUTTER_IDLE_PATH,
                Some(MUTTER_IDLE_IFACE),
                "AddIdleWatch",
                &(threshold_ms,),
            ))
            .map_err(|e| Error::new(format!("Mutter AddIdleWatch failed: {e}")))?;
            reply
                .body()
                .deserialize()
                .map_err(|e| Error::new(format!("invalid Mutter idle watch ID: {e}")))
        }

        fn add_user_active_watch(&self) -> Result<u32> {
            let reply = block_on(self.0.call_method(
                Some(MUTTER_IDLE_BUS),
                MUTTER_IDLE_PATH,
                Some(MUTTER_IDLE_IFACE),
                "AddUserActiveWatch",
                &(),
            ))
            .map_err(|e| Error::new(format!("Mutter AddUserActiveWatch failed: {e}")))?;
            reply
                .body()
                .deserialize()
                .map_err(|e| Error::new(format!("invalid Mutter watch ID: {e}")))
        }

        fn remove_watch(&self, id: u32) {
            // Best effort: Mutter may already have dropped a watch that fired.
            let _ = block_on(self.0.call_method(
                Some(MUTTER_IDLE_BUS),
                MUTTER_IDLE_PATH,
                Some(MUTTER_IDLE_IFACE),
                "RemoveWatch",
                &(id,),
            ));
        }
    }

    impl LinuxPresenceSource {
        fn gnome_idle_inhibited(&self) -> bool {
            let Ok(reply) = block_on(self.session_conn.call_method(
                Some(SESSION_MANAGER_BUS),
                SESSION_MANAGER_PATH,
                Some(SESSION_MANAGER_IFACE),
                "IsInhibited",
                &(SESSION_MANAGER_INHIBIT_IDLE,),
            )) else {
                return false;
            };
            reply.body().deserialize::<bool>().unwrap_or(false)
        }

        fn logind_idle_inhibited(&self) -> bool {
            type InhibitorRow = (String, String, String, String, u32, u32);
            let Ok(reply) = block_on(self.system_conn.call_method(
                Some(LOGIND_BUS),
                LOGIND_PATH,
                Some(LOGIND_MANAGER_IFACE),
                "ListInhibitors",
                &(),
            )) else {
                return false;
            };
            let Ok(list) = reply.body().deserialize::<Vec<InhibitorRow>>() else {
                return false;
            };
            list.into_iter().any(|(what, _who, _why, mode, uid, _pid)| {
                uid == self.own_uid && mode == "block" && what.split(':').any(|item| item == "idle")
            })
        }
    }

    impl LinuxPresenceSource {
        fn lock_watches(&self) -> std::sync::MutexGuard<'_, WatchRegistry> {
            self.watches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        fn release_watches(&self) {
            self.lock_watches()
                .release(&MutterWatches(&self.session_conn));
        }
    }

    impl PresenceSource for LinuxPresenceSource {
        fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
            self.lock_watches()
                .arm_idle(&MutterWatches(&self.session_conn), threshold_ms)
        }

        fn idle_time_ms(&self) -> Option<u64> {
            let reply = block_on(self.session_conn.call_method(
                Some(MUTTER_IDLE_BUS),
                MUTTER_IDLE_PATH,
                Some(MUTTER_IDLE_IFACE),
                "GetIdletime",
                &(),
            ))
            .ok()?;
            reply.body().deserialize::<u64>().ok()
        }

        fn arm_user_active_watch(&self) -> Result<()> {
            self.lock_watches()
                .arm_user_active(&MutterWatches(&self.session_conn))
        }

        fn is_idle_inhibited(&self) -> bool {
            self.gnome_idle_inhibited() || self.logind_idle_inhibited()
        }
    }

    pub(super) fn run(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
        // SAFETY: geteuid has no preconditions and returns this process's effective UID.
        let own_uid = unsafe { libc::geteuid() };
        // Register Mutter watches and listen for addressed WatchFired signals
        // on the same session D-Bus connection so Mutter's unicast signal
        // reaches our watcher.
        let session_conn = block_on(Connection::session())
            .map_err(|e| Error::new(format!("cannot reach the session D-Bus: {e}")))?;
        let system_conn = block_on(Connection::system())
            .map_err(|e| Error::new(format!("cannot reach the system D-Bus: {e}")))?;

        add_session_rules(&session_conn)?;
        add_system_rules(&system_conn)?;

        let source = Arc::new(LinuxPresenceSource {
            session_conn: session_conn.clone(),
            system_conn: system_conn.clone(),
            own_uid,
            watches: Mutex::new(WatchRegistry::default()),
        });

        let (tx, rx) = mpsc::channel::<PresenceEvent>();
        let stopping = Arc::new(AtomicBool::new(false));

        let stop_tx = tx.clone();
        let stop_flag = Arc::clone(&stopping);
        thread::Builder::new()
            .name("barged-presence-stop".to_string())
            .spawn(move || {
                let _ = stop_rx.recv();
                stop_flag.store(true, Ordering::SeqCst);
                let _ = stop_tx.send(PresenceEvent::Stop);
            })
            .map_err(|e| Error::new(format!("cannot start presence stop watcher: {e}")))?;

        spawn_session_watcher(
            session_conn,
            Arc::clone(&source),
            tx.clone(),
            Arc::clone(&stopping),
        )?;
        spawn_system_watcher(
            system_conn.clone(),
            Arc::clone(&source),
            own_uid,
            tx,
            stopping,
        )?;

        let clock: Arc<dyn PresenceClock> = Arc::new(MonotonicSystemClock::default());
        let mut monitor = PresenceMonitor::new(output, source.clone(), clock);
        let initial_session = query_logind_session(&system_conn, own_uid);
        let result = monitor
            .init(initial_session)
            .and_then(|()| monitor.run_loop(&rx));
        source.release_watches();
        result
    }

    fn add_session_rules(conn: &Connection) -> Result<()> {
        block_on(async {
            let dbus = zbus::fdo::DBusProxy::new(conn)
                .await
                .map_err(|e| Error::new(format!("cannot reach session bus match rules: {e}")))?;
            let rules = [
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(MUTTER_IDLE_BUS)
                    .interface(MUTTER_IDLE_IFACE)
                    .member("WatchFired")
                    .path(MUTTER_IDLE_PATH)
                    .build()
                    .map_err(|e| Error::new(format!("cannot build Mutter watch rule: {e}")))?,
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(SESSION_MANAGER_BUS)
                    .interface(SESSION_MANAGER_IFACE)
                    .member("InhibitorAdded")
                    .build()
                    .map_err(|e| Error::new(format!("cannot build InhibitorAdded rule: {e}")))?,
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(SESSION_MANAGER_BUS)
                    .interface(SESSION_MANAGER_IFACE)
                    .member("InhibitorRemoved")
                    .build()
                    .map_err(|e| Error::new(format!("cannot build InhibitorRemoved rule: {e}")))?,
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender("org.freedesktop.DBus")
                    .interface("org.freedesktop.DBus")
                    .member("NameOwnerChanged")
                    .add_arg(MUTTER_IDLE_BUS)
                    .build()
                    .map_err(|e| Error::new(format!("cannot build NameOwnerChanged rule: {e}")))?,
            ];
            for rule in rules {
                dbus.add_match_rule(rule)
                    .await
                    .map_err(|e| Error::new(format!("cannot add session D-Bus match rule: {e}")))?;
            }
            Ok(())
        })
    }

    fn add_system_rules(conn: &Connection) -> Result<()> {
        block_on(async {
            let dbus = zbus::fdo::DBusProxy::new(conn)
                .await
                .map_err(|e| Error::new(format!("cannot reach system bus match rules: {e}")))?;
            let rules = [
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(LOGIND_BUS)
                    .interface(LOGIND_MANAGER_IFACE)
                    .member("PrepareForSleep")
                    .build()
                    .map_err(|e| Error::new(format!("cannot build PrepareForSleep rule: {e}")))?,
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(LOGIND_BUS)
                    .interface(LOGIND_MANAGER_IFACE)
                    .member("SessionNew")
                    .build()
                    .map_err(|e| Error::new(format!("cannot build SessionNew rule: {e}")))?,
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(LOGIND_BUS)
                    .interface(LOGIND_MANAGER_IFACE)
                    .member("SessionRemoved")
                    .build()
                    .map_err(|e| Error::new(format!("cannot build SessionRemoved rule: {e}")))?,
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender(LOGIND_BUS)
                    .interface(DBUS_PROPS_IFACE)
                    .member("PropertiesChanged")
                    .build()
                    .map_err(|e| {
                        Error::new(format!("cannot build logind PropertiesChanged rule: {e}"))
                    })?,
            ];
            for rule in rules {
                dbus.add_match_rule(rule)
                    .await
                    .map_err(|e| Error::new(format!("cannot add system D-Bus match rule: {e}")))?;
            }
            Ok(())
        })
    }

    fn spawn_session_watcher(
        conn: Connection,
        source: Arc<LinuxPresenceSource>,
        tx: mpsc::Sender<PresenceEvent>,
        stopping: Arc<AtomicBool>,
    ) -> Result<()> {
        let mut messages = MessageStream::from(&conn);
        thread::Builder::new()
            .name("barged-presence-session".to_string())
            .spawn(move || {
                block_on(async move {
                    while let Some(message) = messages.next().await {
                        if stopping.load(Ordering::SeqCst) {
                            break;
                        }
                        let Ok(message) = message else {
                            break;
                        };
                        let header = message.header();
                        let (Some(iface), Some(member)) = (header.interface(), header.member())
                        else {
                            continue;
                        };
                        match (iface.as_str(), member.as_str()) {
                            (MUTTER_IDLE_IFACE, "WatchFired") => {
                                if let Ok(id) = message.body().deserialize::<u32>() {
                                    let event = source.lock_watches().fired(id);
                                    if let Some(event) = event {
                                        let _ = tx.send(event);
                                    }
                                }
                            }
                            (SESSION_MANAGER_IFACE, "InhibitorAdded" | "InhibitorRemoved") => {
                                let _ = tx.send(PresenceEvent::InhibitorChanged(
                                    source.is_idle_inhibited(),
                                ));
                            }
                            ("org.freedesktop.DBus", "NameOwnerChanged") => {
                                if let Ok((name, _old, new_owner)) =
                                    message.body().deserialize::<(String, String, String)>()
                                {
                                    if name == MUTTER_IDLE_BUS {
                                        source.lock_watches().clear();
                                        let _ = tx.send(PresenceEvent::IdleMonitorAvailable(
                                            !new_owner.is_empty(),
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if !stopping.load(Ordering::SeqCst) {
                        let _ = tx.send(PresenceEvent::IdleMonitorAvailable(false));
                    }
                });
            })
            .map_err(|e| Error::new(format!("cannot start session presence watcher: {e}")))?;
        Ok(())
    }

    fn spawn_system_watcher(
        conn: Connection,
        source: Arc<LinuxPresenceSource>,
        own_uid: u32,
        tx: mpsc::Sender<PresenceEvent>,
        stopping: Arc<AtomicBool>,
    ) -> Result<()> {
        let query_conn = conn.clone();
        let mut messages = MessageStream::from(&conn);
        thread::Builder::new()
            .name("barged-presence-logind".to_string())
            .spawn(move || {
                block_on(async move {
                    while let Some(message) = messages.next().await {
                        if stopping.load(Ordering::SeqCst) {
                            break;
                        }
                        let Ok(message) = message else {
                            break;
                        };
                        let header = message.header();
                        let (Some(iface), Some(member)) = (header.interface(), header.member())
                        else {
                            continue;
                        };
                        match (iface.as_str(), member.as_str()) {
                            (LOGIND_MANAGER_IFACE, "PrepareForSleep") => {
                                if let Ok(starting) = message.body().deserialize::<bool>() {
                                    let monotonic = (!starting)
                                        .then(|| clock_time(libc::CLOCK_MONOTONIC))
                                        .flatten();
                                    let _ = tx.send(PresenceEvent::PrepareForSleep {
                                        starting,
                                        monotonic,
                                    });
                                }
                            }
                            (LOGIND_MANAGER_IFACE, "SessionNew" | "SessionRemoved") => {
                                let _ = tx.send(PresenceEvent::SessionChanged(
                                    query_logind_session(&query_conn, own_uid),
                                ));
                            }
                            (DBUS_PROPS_IFACE, "PropertiesChanged") => {
                                if let Ok((changed_iface, changed, invalidated)) =
                                    message.body().deserialize::<(
                                        String,
                                        HashMap<String, OwnedVariant>,
                                        Vec<String>,
                                    )>()
                                {
                                    if changed_iface == LOGIND_SESSION_IFACE
                                        && (changed.contains_key("LockedHint")
                                            || changed.contains_key("Active")
                                            || invalidated
                                                .iter()
                                                .any(|k| k == "LockedHint" || k == "Active"))
                                    {
                                        let _ = tx.send(PresenceEvent::SessionChanged(
                                            query_logind_session(&query_conn, own_uid),
                                        ));
                                    } else if changed_iface == LOGIND_MANAGER_IFACE
                                        && (changed.contains_key("BlockInhibited")
                                            || invalidated.iter().any(|k| k == "BlockInhibited"))
                                    {
                                        let _ = tx.send(PresenceEvent::InhibitorChanged(
                                            source.is_idle_inhibited(),
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if !stopping.load(Ordering::SeqCst) {
                        let _ = tx.send(PresenceEvent::SessionChanged(SessionState::Unknown));
                    }
                });
            })
            .map_err(|e| Error::new(format!("cannot start logind presence watcher: {e}")))?;
        Ok(())
    }

    fn query_logind_session(connection: &Connection, own_uid: u32) -> SessionState {
        type SessionRow = (String, u32, String, String, OwnedObjectPath);
        block_on(async {
            let Ok(reply) = connection
                .call_method(
                    Some(LOGIND_BUS),
                    LOGIND_PATH,
                    Some(LOGIND_MANAGER_IFACE),
                    "ListSessions",
                    &(),
                )
                .await
            else {
                return SessionState::Unknown;
            };
            let Ok(sessions) = reply.body().deserialize::<Vec<SessionRow>>() else {
                return SessionState::Unknown;
            };

            let mut saw_locked = false;
            let mut saw_unknown = false;
            for (_id, uid, _user, seat, path) in sessions {
                if seat.is_empty() || uid != own_uid {
                    continue;
                }
                let Ok(props_reply) = connection
                    .call_method(
                        Some(LOGIND_BUS),
                        path.as_str(),
                        Some(DBUS_PROPS_IFACE),
                        "GetAll",
                        &(LOGIND_SESSION_IFACE,),
                    )
                    .await
                else {
                    saw_unknown = true;
                    continue;
                };
                let Ok(props): std::result::Result<HashMap<String, OwnedVariant>, _> =
                    props_reply.body().deserialize()
                else {
                    saw_unknown = true;
                    continue;
                };
                let session_type = props.get("Type").and_then(|v| <&str>::try_from(v).ok());
                let active = props.get("Active").and_then(|v| bool::try_from(v).ok());
                let locked_hint = props.get("LockedHint").and_then(|v| bool::try_from(v).ok());
                let Some(kind) = session_type else {
                    saw_unknown = true;
                    continue;
                };
                if !matches!(kind, "x11" | "wayland") {
                    continue;
                }
                match (active, locked_hint) {
                    (Some(true), Some(false)) => return SessionState::ActiveGraphical,
                    (_, Some(true)) => saw_locked = true,
                    (Some(false), _) => {}
                    _ => saw_unknown = true,
                }
            }

            if saw_locked {
                SessionState::Locked
            } else if saw_unknown {
                SessionState::Unknown
            } else {
                SessionState::Inactive
            }
        })
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_void, CStr};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::thread;
    use std::time::Duration;

    use super::{
        MonotonicSystemClock, PresenceClock, PresenceEvent, PresenceMonitor, PresenceSource,
        SessionState,
    };
    use crate::{Error, Result};

    /// Bounded re-check interval while the unlocked macOS session is idle or
    /// display-inhibited (allowed by the macOS platform exception; while active
    /// without an inhibitor, waits adaptively until the 5m threshold).
    const MACOS_IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const CF_NUMBER_SINT64_TYPE: isize = 4;
    const CF_NOTIFICATION_DELIVER_IMMEDIATELY: isize = 4;
    const CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: u32 = 0;
    const CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;
    const IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
    const IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
    const IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;
    const IO_RETURN_SUCCESS: i32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
        fn CGEventSourceSecondsSinceLastEventType(state_id: u32, event_type: u32) -> f64;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFStringCreateWithCString(
            allocator: *const c_void,
            text: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
        fn CFGetTypeID(value: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(value: *const c_void) -> u8;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(value: *const c_void);
        fn CFNotificationCenterGetDistributedCenter() -> *const c_void;
        fn CFNotificationCenterGetDarwinNotifyCenter() -> *const c_void;
        fn CFNotificationCenterAddObserver(
            center: *const c_void,
            observer: *const c_void,
            callback: extern "C" fn(
                *const c_void,
                *mut c_void,
                *const c_void,
                *const c_void,
                *const c_void,
            ),
            name: *const c_void,
            object: *const c_void,
            suspension_behavior: isize,
        );
        fn CFNotificationCenterRemoveEveryObserver(center: *const c_void, observer: *const c_void);
        fn CFRunLoopGetCurrent() -> *mut c_void;
        fn CFRunLoopRunInMode(
            mode: *const c_void,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
        fn CFRunLoopStop(rl: *mut c_void);
        fn CFRunLoopAddSource(rl: *mut c_void, source: *const c_void, mode: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMCopyAssertionsStatus(assertions_status: *mut *const c_void) -> i32;
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            port_ref: *mut *mut c_void,
            callback: extern "C" fn(*mut c_void, u32, u32, *mut c_void),
            notifier: *mut u32,
        ) -> u32;
        fn IONotificationPortGetRunLoopSource(notify: *mut c_void) -> *const c_void;
        fn IONotificationPortDestroy(notify: *mut c_void);
        fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
        fn IOAllowPowerChange(kernel_port: u32, notification_id: isize) -> i32;
        fn IOServiceClose(connect: u32) -> i32;
    }

    struct SendRunLoop(*mut c_void);
    // SAFETY: `CFRunLoopRef` is retained across threads only to invoke the
    // documented thread-safe `CFRunLoopStop` and `CFRelease` on teardown.
    unsafe impl Send for SendRunLoop {}

    #[derive(Default)]
    struct RunLoopSlot {
        run_loop: Mutex<Option<SendRunLoop>>,
        ready: Condvar,
    }

    struct CallbackContext {
        tx: mpsc::Sender<PresenceEvent>,
        clock: Arc<MonotonicSystemClock>,
        power_port: Mutex<u32>,
    }

    struct MacosPresenceSource;

    impl PresenceSource for MacosPresenceSource {
        fn arm_idle_watch(&self, _threshold_ms: u64) -> Result<()> {
            self.idle_time_ms()
                .map(|_| ())
                .ok_or_else(|| Error::new("CoreGraphics idle counter is unavailable"))
        }

        fn idle_time_ms(&self) -> Option<u64> {
            // SAFETY: CoreGraphics thread-safe query taking scalar integer arguments.
            let seconds = unsafe {
                CGEventSourceSecondsSinceLastEventType(
                    CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
                    CG_ANY_INPUT_EVENT_TYPE,
                )
            };
            (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u64)
        }

        fn arm_user_active_watch(&self) -> Result<()> {
            Ok(())
        }

        fn is_idle_inhibited(&self) -> bool {
            let mut status_dict: *const c_void = std::ptr::null();
            // SAFETY: `status_dict` is a valid out-pointer; when `IO_RETURN_SUCCESS`,
            // CoreFoundation owns the returned dictionary and we release it below.
            let rc = unsafe { IOPMCopyAssertionsStatus(&raw mut status_dict) };
            if rc != IO_RETURN_SUCCESS || status_dict.is_null() {
                return false;
            }
            let inhibited = dict_positive_i64(status_dict, c"PreventUserIdleDisplaySleep")
                || dict_positive_i64(status_dict, c"NoDisplaySleepAssertion");
            // SAFETY: `status_dict` was returned non-null by `IOPMCopyAssertionsStatus`.
            unsafe { CFRelease(status_dict) };
            inhibited
        }
    }

    fn dict_positive_i64(dict: *const c_void, key: &CStr) -> bool {
        // SAFETY: `key` is a valid NUL-terminated static C string, and `dict` is
        // a valid retained CFDictionary for the duration of this call.
        unsafe {
            let cf_key =
                CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), CF_STRING_ENCODING_UTF8);
            if cf_key.is_null() {
                return false;
            }
            let value = CFDictionaryGetValue(dict, cf_key);
            let active = if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
                false
            } else {
                let mut count: i64 = 0;
                CFNumberGetValue(
                    value,
                    CF_NUMBER_SINT64_TYPE,
                    (&raw mut count).cast::<c_void>(),
                ) != 0
                    && count > 0
            };
            CFRelease(cf_key);
            active
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DictBool {
        Absent,
        Value(bool),
        Malformed,
    }

    fn dict_bool(dict: *const c_void, key: &CStr) -> DictBool {
        // SAFETY: `key` is a valid NUL-terminated static C string, and `dict` is
        // a valid retained CFDictionary for the duration of this call.
        unsafe {
            let cf_key =
                CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), CF_STRING_ENCODING_UTF8);
            if cf_key.is_null() {
                return DictBool::Malformed;
            }
            let value = CFDictionaryGetValue(dict, cf_key);
            let result = if value.is_null() {
                DictBool::Absent
            } else if CFGetTypeID(value) == CFBooleanGetTypeID() {
                DictBool::Value(CFBooleanGetValue(value) != 0)
            } else {
                DictBool::Malformed
            };
            CFRelease(cf_key);
            result
        }
    }

    /// Classify a macOS WindowServer session dictionary.
    ///
    /// Apple defines `kCGSessionOnConsoleKey` as `"kCGSSessionOnConsoleKey"`.
    /// Missing or malformed console-ownership evidence returns `Unknown`; an
    /// explicit `false` reports `Inactive` (fast-user-switched off-console);
    /// WindowServer omits `CGSSessionScreenIsLocked` when unlocked, whereas a
    /// malformed lock value fails closed to `Unknown`.
    fn classify_macos_session(on_console: DictBool, screen_locked: DictBool) -> SessionState {
        match on_console {
            DictBool::Value(false) => SessionState::Inactive,
            DictBool::Absent | DictBool::Malformed => SessionState::Unknown,
            DictBool::Value(true) => match screen_locked {
                DictBool::Value(true) => SessionState::Locked,
                DictBool::Value(false) | DictBool::Absent => SessionState::ActiveGraphical,
                DictBool::Malformed => SessionState::Unknown,
            },
        }
    }

    fn query_macos_session() -> SessionState {
        // SAFETY: `CGSessionCopyCurrentDictionary` takes no inputs and returns
        // either null or a retained CFDictionary that we release below.
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return SessionState::Unknown;
            }
            let on_console = dict_bool(dict, c"kCGSSessionOnConsoleKey");
            let screen_locked = dict_bool(dict, c"CGSSessionScreenIsLocked");
            CFRelease(dict);
            classify_macos_session(on_console, screen_locked)
        }
    }

    extern "C" fn session_notification_cb(
        _center: *const c_void,
        observer: *mut c_void,
        _name: *const c_void,
        _object: *const c_void,
        _user_info: *const c_void,
    ) {
        if observer.is_null() {
            return;
        }
        // SAFETY: `observer` points to an `Arc<CallbackContext>` leaked for the
        // lifetime of the runloop thread and reclaimed only after observers are removed.
        let ctx = unsafe { &*(observer.cast::<CallbackContext>()) };
        let _ = ctx
            .tx
            .send(PresenceEvent::SessionChanged(query_macos_session()));
    }

    extern "C" fn darwin_notification_cb(
        _center: *const c_void,
        observer: *mut c_void,
        _name: *const c_void,
        _object: *const c_void,
        _user_info: *const c_void,
    ) {
        if observer.is_null() {
            return;
        }
        // SAFETY: `observer` points to the live `CallbackContext` for the runloop thread.
        let ctx = unsafe { &*(observer.cast::<CallbackContext>()) };
        let _ = ctx.tx.send(PresenceEvent::Refresh);
    }

    extern "C" fn power_notification_cb(
        refcon: *mut c_void,
        _service: u32,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` points to the live `CallbackContext` for the runloop thread.
        let ctx = unsafe { &*(refcon.cast::<CallbackContext>()) };
        match message_type {
            IO_MESSAGE_CAN_SYSTEM_SLEEP => {
                let port = *ctx
                    .power_port
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if port != 0 {
                    // SAFETY: `port` is the live root domain connection and `message_argument`
                    // carries the notification ID passed by IOKit.
                    unsafe { IOAllowPowerChange(port, message_argument as isize) };
                }
            }
            IO_MESSAGE_SYSTEM_WILL_SLEEP => {
                let port = *ctx
                    .power_port
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if port != 0 {
                    // SAFETY: `port` is the live root domain connection and `message_argument`
                    // carries the notification ID passed by IOKit.
                    unsafe { IOAllowPowerChange(port, message_argument as isize) };
                }
                let _ = ctx.tx.send(PresenceEvent::PrepareForSleep {
                    starting: true,
                    monotonic: ctx.clock.monotonic(),
                });
            }
            IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
                let _ = ctx.tx.send(PresenceEvent::PrepareForSleep {
                    starting: false,
                    monotonic: ctx.clock.monotonic(),
                });
            }
            _ => {}
        }
    }

    pub(super) fn run(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
        let clock = Arc::new(MonotonicSystemClock::default());
        let source = Arc::new(MacosPresenceSource);
        let (tx, rx) = mpsc::channel::<PresenceEvent>();
        let stopping = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(RunLoopSlot::default());

        let stop_tx = tx.clone();
        let stop_flag = Arc::clone(&stopping);
        let stop_slot = Arc::clone(&slot);
        thread::Builder::new()
            .name("barged-presence-stop".to_string())
            .spawn(move || {
                let _ = stop_rx.recv();
                stop_flag.store(true, Ordering::SeqCst);
                {
                    let guard = stop_slot
                        .run_loop
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(rl) = guard.as_ref().map(|s| s.0) {
                        // SAFETY: holding `stop_slot.run_loop` guarantees `run()`
                        // cannot take and `CFRelease` the run loop before
                        // `CFRunLoopStop` returns.
                        unsafe { CFRunLoopStop(rl) };
                    }
                }
                let _ = stop_tx.send(PresenceEvent::Stop);
            })
            .map_err(|e| Error::new(format!("cannot start presence stop watcher: {e}")))?;

        let ctx = Arc::new(CallbackContext {
            tx,
            clock: Arc::clone(&clock),
            power_port: Mutex::new(0),
        });
        let runloop_thread = spawn_macos_watcher(ctx, Arc::clone(&slot), Arc::clone(&stopping))?;

        let clock_dyn: Arc<dyn PresenceClock> = clock;
        let mut monitor = PresenceMonitor::new(output, source, clock_dyn)
            .with_refresh_interval(Some(MACOS_IDLE_CHECK_INTERVAL));
        let outcome = monitor
            .init(query_macos_session())
            .and_then(|()| monitor.run_loop(&rx));

        stopping.store(true, Ordering::SeqCst);
        let rl_to_release = {
            let mut guard = slot
                .run_loop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take().map(|s| s.0)
        };
        if let Some(rl) = rl_to_release {
            // SAFETY: `rl` was retained for this cleanup path and `CFRunLoopStop`
            // is thread-safe.
            unsafe {
                CFRunLoopStop(rl);
                CFRelease(rl.cast::<c_void>());
            }
        }
        let _ = runloop_thread.join();
        outcome
    }

    fn spawn_macos_watcher(
        ctx: Arc<CallbackContext>,
        slot: Arc<RunLoopSlot>,
        stopping: Arc<AtomicBool>,
    ) -> Result<thread::JoinHandle<()>> {
        thread::Builder::new()
            .name("barged-presence-macos".to_string())
            .spawn(move || {
                let raw_ctx = Arc::into_raw(Arc::clone(&ctx)).cast::<c_void>().cast_mut();
                // SAFETY: CoreFoundation runloop, distributed/Darwin notification centers,
                // and IOKit power registration are initialized and torn down on this thread;
                // `raw_ctx` stays valid until all observers and power ports are deregistered.
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    CFRetain(rl.cast::<c_void>());
                    {
                        let mut guard = slot
                            .run_loop
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *guard = Some(SendRunLoop(rl));
                        slot.ready.notify_all();
                    }

                    let dist = CFNotificationCenterGetDistributedCenter();
                    for name in [
                        c"com.apple.screenIsLocked",
                        c"com.apple.screenIsUnlocked",
                        c"com.apple.screensaver.didstart",
                        c"com.apple.screensaver.didstop",
                        c"com.apple.sessionDidResignActive",
                        c"com.apple.sessionDidBecomeActive",
                    ] {
                        let cf_name = CFStringCreateWithCString(
                            std::ptr::null(),
                            name.as_ptr(),
                            CF_STRING_ENCODING_UTF8,
                        );
                        if !cf_name.is_null() {
                            CFNotificationCenterAddObserver(
                                dist,
                                raw_ctx,
                                session_notification_cb,
                                cf_name,
                                std::ptr::null(),
                                CF_NOTIFICATION_DELIVER_IMMEDIATELY,
                            );
                            CFRelease(cf_name);
                        }
                    }

                    let darwin = CFNotificationCenterGetDarwinNotifyCenter();
                    for name in [
                        c"com.apple.coregraphics.GUIConsoleSessionChanged",
                        c"com.apple.coregraphics.GUISessionUserChanged",
                    ] {
                        let cf_name = CFStringCreateWithCString(
                            std::ptr::null(),
                            name.as_ptr(),
                            CF_STRING_ENCODING_UTF8,
                        );
                        if !cf_name.is_null() {
                            CFNotificationCenterAddObserver(
                                darwin,
                                raw_ctx,
                                session_notification_cb,
                                cf_name,
                                std::ptr::null(),
                                0,
                            );
                            CFRelease(cf_name);
                        }
                    }
                    let advisory_name = CFStringCreateWithCString(
                        std::ptr::null(),
                        c"com.apple.system.powermanagement.SystemLoadAdvisory".as_ptr(),
                        CF_STRING_ENCODING_UTF8,
                    );
                    if !advisory_name.is_null() {
                        CFNotificationCenterAddObserver(
                            darwin,
                            raw_ctx,
                            darwin_notification_cb,
                            advisory_name,
                            std::ptr::null(),
                            0,
                        );
                        CFRelease(advisory_name);
                    }

                    let mut notify_port: *mut c_void = std::ptr::null_mut();
                    let mut notifier: u32 = 0;
                    let root_port = IORegisterForSystemPower(
                        raw_ctx,
                        &raw mut notify_port,
                        power_notification_cb,
                        &raw mut notifier,
                    );
                    if root_port != 0 && !notify_port.is_null() {
                        *ctx.power_port
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = root_port;
                        let power_source = IONotificationPortGetRunLoopSource(notify_port);
                        if !power_source.is_null() {
                            CFRunLoopAddSource(rl, power_source, kCFRunLoopDefaultMode);
                        }
                    }

                    while !stopping.load(Ordering::SeqCst) {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 3600.0, 0);
                    }

                    CFNotificationCenterRemoveEveryObserver(dist, raw_ctx);
                    CFNotificationCenterRemoveEveryObserver(darwin, raw_ctx);
                    if root_port != 0 {
                        *ctx.power_port
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
                        IODeregisterForSystemPower(&raw mut notifier);
                        if !notify_port.is_null() {
                            IONotificationPortDestroy(notify_port);
                        }
                        IOServiceClose(root_port);
                    }
                    drop(Arc::from_raw(raw_ctx.cast::<CallbackContext>()));
                }
            })
            .map_err(|e| Error::new(format!("cannot start macOS presence watcher: {e}")))
    }

    #[cfg(test)]
    mod tests {
        use super::{classify_macos_session, DictBool};
        use crate::presence::SessionState;

        #[test]
        fn macos_session_classifies_console_ownership_locks_and_missing_evidence() {
            assert_eq!(
                classify_macos_session(DictBool::Value(true), DictBool::Absent),
                SessionState::ActiveGraphical
            );
            assert_eq!(
                classify_macos_session(DictBool::Value(true), DictBool::Value(false)),
                SessionState::ActiveGraphical
            );
            assert_eq!(
                classify_macos_session(DictBool::Value(true), DictBool::Value(true)),
                SessionState::Locked
            );
            assert_eq!(
                classify_macos_session(DictBool::Value(false), DictBool::Absent),
                SessionState::Inactive
            );
            assert_eq!(
                classify_macos_session(DictBool::Value(false), DictBool::Value(false)),
                SessionState::Inactive
            );
            assert_eq!(
                classify_macos_session(DictBool::Absent, DictBool::Absent),
                SessionState::Unknown
            );
            assert_eq!(
                classify_macos_session(DictBool::Malformed, DictBool::Absent),
                SessionState::Unknown
            );
            assert_eq!(
                classify_macos_session(DictBool::Value(true), DictBool::Malformed),
                SessionState::Unknown
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakeClock {
        unix_ms: AtomicU64,
        monotonic_ms: AtomicU64,
    }

    impl FakeClock {
        fn new(unix_ms: u64, monotonic_ms: u64) -> Self {
            Self {
                unix_ms: AtomicU64::new(unix_ms),
                monotonic_ms: AtomicU64::new(monotonic_ms),
            }
        }

        fn advance(&self, delta_ms: u64) {
            self.unix_ms.fetch_add(delta_ms, Ordering::SeqCst);
            self.monotonic_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now_unix_ms(&self) -> u64 {
            self.unix_ms.load(Ordering::SeqCst)
        }
    }

    impl PresenceClock for FakeClock {
        fn monotonic(&self) -> Option<Duration> {
            Some(Duration::from_millis(
                self.monotonic_ms.load(Ordering::SeqCst),
            ))
        }
    }

    struct FakeSource {
        idle_ms: Mutex<Option<u64>>,
        inhibited: AtomicBool,
        armed_count: AtomicUsize,
        fail_idle_watch: AtomicBool,
        idle_thresholds: Mutex<Vec<u64>>,
    }

    impl FakeSource {
        fn new(idle_ms: Option<u64>) -> Self {
            Self {
                idle_ms: Mutex::new(idle_ms),
                inhibited: AtomicBool::new(false),
                armed_count: AtomicUsize::new(0),
                fail_idle_watch: AtomicBool::new(false),
                idle_thresholds: Mutex::new(Vec::new()),
            }
        }

        fn set_idle_ms(&self, value: Option<u64>) {
            *self.idle_ms.lock().unwrap() = value;
        }
    }

    impl PresenceSource for FakeSource {
        fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
            if self.fail_idle_watch.load(Ordering::SeqCst) {
                Err(Error::new("idle watch unavailable"))
            } else {
                self.idle_thresholds.lock().unwrap().push(threshold_ms);
                Ok(())
            }
        }

        fn idle_time_ms(&self) -> Option<u64> {
            *self.idle_ms.lock().unwrap()
        }

        fn arm_user_active_watch(&self) -> Result<()> {
            self.armed_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn is_idle_inhibited(&self) -> bool {
            self.inhibited.load(Ordering::SeqCst)
        }
    }

    fn read_doc(path: &Path) -> PresenceDocument {
        let bytes = fs::read(path).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().ino()
    }

    #[test]
    fn helper_writes_atomically_only_on_transitions_plus_heartbeats() {
        let temp = barge::testing::TempDir::new("barged-presence-transitions").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(1_000_000, 10_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();

        let first = read_doc(&out);
        assert_eq!(first.schema, PRESENCE_SCHEMA);
        assert_eq!(first.state, PresenceState::Active);
        assert_eq!(first.since_unix_ms, 1_000_000);
        assert_eq!(first.refreshed_at_unix_ms, 1_000_000);
        assert_eq!(first.source, SOURCE_IDLE_MONITOR);
        let first_inode = inode(&out);

        // No temporary files remain in the directory after atomic rename.
        let entries: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["tom.json"]);

        // Repeated UserActive event without a state change does NOT rewrite.
        clock.advance(10_000);
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        monitor.tick_heartbeat().unwrap();
        assert_eq!(inode(&out), first_inode);
        assert_eq!(read_doc(&out).refreshed_at_unix_ms, 1_000_000);

        // Before the 5-minute heartbeat, tick_heartbeat is a no-op.
        clock.advance(289_999);
        monitor.tick_heartbeat().unwrap();
        assert_eq!(inode(&out), first_inode);

        // At 5 minutes, heartbeat atomically replaces the file with a fresh
        // refreshed_at while preserving since_unix_ms.
        clock.advance(1);
        monitor.tick_heartbeat().unwrap();
        let heartbeat_inode = inode(&out);
        assert_ne!(heartbeat_inode, first_inode);
        let after_hb = read_doc(&out);
        assert_eq!(after_hb.state, PresenceState::Active);
        assert_eq!(after_hb.since_unix_ms, 1_000_000);
        assert_eq!(after_hb.refreshed_at_unix_ms, 1_300_000);

        // Idle watch fires -> transitions to Idle and arms UserActiveWatch.
        clock.advance(5_000);
        source.set_idle_ms(Some(300_000));
        monitor
            .handle_event(PresenceEvent::IdleThresholdReached)
            .unwrap();
        let idle_inode = inode(&out);
        assert_ne!(idle_inode, heartbeat_inode);
        assert_eq!(source.armed_count.load(Ordering::SeqCst), 1);
        let idle_doc = read_doc(&out);
        assert_eq!(idle_doc.state, PresenceState::Idle);
        assert_eq!(idle_doc.since_unix_ms, 1_305_000);
        assert_eq!(idle_doc.refreshed_at_unix_ms, 1_305_000);
        assert_eq!(idle_doc.source, SOURCE_IDLE_MONITOR);

        // Duplicate idle event does not rewrite.
        clock.advance(1_000);
        monitor
            .handle_event(PresenceEvent::IdleThresholdReached)
            .unwrap();
        assert_eq!(inode(&out), idle_inode);

        // Locking flips to Locked; unlocking flips back to Active when input is fresh.
        clock.advance(2_000);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
            .unwrap();
        let locked_doc = read_doc(&out);
        assert_eq!(locked_doc.state, PresenceState::Locked);
        assert_eq!(locked_doc.source, SOURCE_LOGIND);

        clock.advance(2_000);
        source.set_idle_ms(Some(500));
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
            .unwrap();
        let unlocked_doc = read_doc(&out);
        assert_eq!(unlocked_doc.state, PresenceState::Active);
        assert_eq!(unlocked_doc.source, SOURCE_IDLE_MONITOR);

        // Losing console ownership (fast user switching -> Inactive) immediately
        // flips from Active to Idle, and Unknown removes the file.
        clock.advance(2_000);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::Inactive))
            .unwrap();
        let off_console_doc = read_doc(&out);
        assert_eq!(off_console_doc.state, PresenceState::Idle);
        assert_eq!(off_console_doc.source, SOURCE_LOGIND);

        clock.advance(1_000);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::Unknown))
            .unwrap();
        assert!(!out.exists());
    }

    #[test]
    fn proven_resume_reset_reports_idle_at_once() {
        let temp = barge::testing::TempDir::new("barged-presence-proven").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // The resume notice itself proves no input has followed it: idle at once,
        // with no five-minute wait.
        clock.advance(10_000);
        source.set_idle_ms(Some(10_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        let resumed = read_doc(&out);
        assert_eq!(resumed.state, PresenceState::Idle);
        assert_eq!(resumed.source, SOURCE_RESUME_GRACE);
        let resumed_inode = inode(&out);

        // A reset within the 2 s proof window is still the resume itself: the
        // file stays idle and is not rewritten.
        clock.advance(1_500);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(inode(&out), resumed_inode);
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
    }

    #[test]
    fn ambiguous_reset_reads_active_then_idle_after_60_seconds_without_input() {
        let temp = barge::testing::TempDir::new("barged-presence-ambiguous").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(10_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();

        // A reset five seconds after resume cannot be proven the wake: the
        // reading is active, bounded by the post-resume threshold.
        clock.advance(5_000);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
        assert_eq!(read_doc(&out).source, SOURCE_IDLE_MONITOR);
        assert_eq!(source.idle_thresholds.lock().unwrap().last(), Some(&60_000));

        // 55 seconds after that reset, still inside the 60-second bound: active.
        clock.advance(50_000);
        source.set_idle_ms(Some(50_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // 60 seconds after the reset, the idle watch fires: idle.
        clock.advance(10_000);
        source.set_idle_ms(Some(60_000));
        monitor
            .handle_event(PresenceEvent::IdleThresholdReached)
            .unwrap();
        let idle = read_doc(&out);
        assert_eq!(idle.state, PresenceState::Idle);
        assert_eq!(idle.source, SOURCE_IDLE_MONITOR);

        // After that first idle transition, the normal five minutes applies to
        // the next activity.
        clock.advance(600_000);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
        assert_eq!(
            source.idle_thresholds.lock().unwrap().last(),
            Some(&300_000)
        );
    }

    #[test]
    fn input_during_the_window_stays_active() {
        let temp = barge::testing::TempDir::new("barged-presence-window-input").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(10_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();

        // Ambiguous reset at 5 s, then input at 20 s: both read active.
        clock.advance(5_000);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        clock.advance(15_000);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // 40 s after the last input: still inside its 60-second bound.
        clock.advance(40_000);
        source.set_idle_ms(Some(40_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // 60 s after the last input: idle.
        clock.advance(20_000);
        source.set_idle_ms(Some(60_000));
        monitor
            .handle_event(PresenceEvent::IdleThresholdReached)
            .unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
    }

    #[test]
    fn sampled_read_after_wake_and_input_reports_active() {
        // A sampler that first reads after both the wake and one input sees only
        // the input's reset. That reset is ambiguous, so it reads active.
        let temp = barge::testing::TempDir::new("barged-presence-sampled").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(10_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        clock.advance(12_000);
        source.set_idle_ms(Some(2_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
    }

    #[test]
    fn sleep_while_idle_then_resume_without_input_stays_idle() {
        let temp = barge::testing::TempDir::new("barged-presence-idle-resume").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        // Idle for 20 minutes before suspend.
        let source = Arc::new(FakeSource::new(Some(1_200_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        let idle_inode = inode(&out);

        // Resume with the counter untouched: idle, and it stays idle.
        clock.advance(10_000);
        source.set_idle_ms(Some(1_210_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        assert_eq!(inode(&out), idle_inode);
        clock.advance(100_000);
        source.set_idle_ms(Some(1_310_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(inode(&out), idle_inode);
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
    }

    #[test]
    fn sleep_while_active_then_resume_without_input_becomes_idle_at_once() {
        let temp = barge::testing::TempDir::new("barged-presence-active-resume").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // Resume with nobody at the desk: idle right away, not after the
        // five-minute idle watch.
        clock.advance(20_000);
        source.set_idle_ms(Some(20_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        let resumed = read_doc(&out);
        assert_eq!(resumed.state, PresenceState::Idle);
        assert_eq!(resumed.source, SOURCE_RESUME_GRACE);
    }

    /// Wake reset at 5 s, then input at 40 s, then quiet. Input past the old
    /// 30-second window must keep the first-idle bound: the threshold stays 60 s
    /// and idle comes 60 s after the last input, never five minutes.
    fn wake_then_input_after_thirty_seconds(by_watch_events: bool) {
        let temp = barge::testing::TempDir::new("barged-presence-after-window").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(10_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        source.idle_thresholds.lock().unwrap().clear();

        // Wake reset at 5 s: active, the first idle transition 60 s ahead.
        clock.advance(5_000);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // Input at 40 s, past the old window: still active, still bounded.
        clock.advance(35_000);
        source.set_idle_ms(Some(0));
        let input = if by_watch_events {
            PresenceEvent::UserActive
        } else {
            PresenceEvent::Refresh
        };
        monitor.handle_event(input).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // Quiet for 50 s after that input: still active.
        clock.advance(50_000);
        source.set_idle_ms(Some(50_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // 60 s after that input: the first idle transition.
        clock.advance(10_000);
        source.set_idle_ms(Some(60_000));
        let idle = if by_watch_events {
            PresenceEvent::IdleThresholdReached
        } else {
            PresenceEvent::Refresh
        };
        monitor.handle_event(idle).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        assert!(
            source
                .idle_thresholds
                .lock()
                .unwrap()
                .iter()
                .all(|threshold| *threshold == 60_000),
            "no five-minute threshold is armed before the first idle transition"
        );
    }

    /// An untouched counter read at 1 s proves the resume, so the machine reads
    /// idle. Mutter's wake reset at `reset_at_s` then falls under the normal rule:
    /// active with the five-minute threshold. That is the accepted cost of the
    /// planner's ruling for a wake reset after a proven idle.
    fn early_proven_read_then_delayed_wake_reset(reset_at_s: u64, by_watch_events: bool) {
        let temp = barge::testing::TempDir::new("barged-presence-early-proof").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(1_010_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        source.idle_thresholds.lock().unwrap().clear();

        // A sampled read at 1 s sees the counter untouched since before the notice.
        clock.advance(1_000);
        source.set_idle_ms(Some(1_011_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

        // The wake reset: active, under the five-minute rule.
        clock.advance((reset_at_s - 1) * 1_000);
        source.set_idle_ms(Some(0));
        let reset = if by_watch_events {
            PresenceEvent::UserActive
        } else {
            PresenceEvent::Refresh
        };
        monitor.handle_event(reset).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
        assert_eq!(
            source.idle_thresholds.lock().unwrap().last(),
            Some(&300_000)
        );

        // 60 s after that reset: still active, not idle.
        clock.advance(60_000);
        source.set_idle_ms(Some(60_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // Five minutes after that reset: idle.
        clock.advance(240_000);
        source.set_idle_ms(Some(300_000));
        let idle = if by_watch_events {
            PresenceEvent::IdleThresholdReached
        } else {
            PresenceEvent::Refresh
        };
        monitor.handle_event(idle).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        assert!(
            source
                .idle_thresholds
                .lock()
                .unwrap()
                .iter()
                .all(|threshold| *threshold == 300_000),
            "after a proven idle, only the five-minute threshold is armed"
        );
    }

    #[test]
    fn delayed_wake_reset_after_proven_idle_is_five_minutes_on_sampled_reads() {
        early_proven_read_then_delayed_wake_reset(5, false);
    }

    #[test]
    fn delayed_wake_reset_after_proven_idle_is_five_minutes_on_watch_events() {
        early_proven_read_then_delayed_wake_reset(5, true);
    }

    #[test]
    fn a_reset_40_seconds_after_proven_idle_is_five_minutes_on_sampled_reads() {
        early_proven_read_then_delayed_wake_reset(40, false);
    }

    #[test]
    fn a_reset_40_seconds_after_proven_idle_is_five_minutes_on_watch_events() {
        early_proven_read_then_delayed_wake_reset(40, true);
    }

    #[test]
    fn real_input_long_after_proven_idle_uses_the_five_minute_threshold() {
        let temp = barge::testing::TempDir::new("barged-presence-long-input").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(1_010_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        clock.advance(1_000);
        source.set_idle_ms(Some(1_011_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        source.idle_thresholds.lock().unwrap().clear();

        // Real input 600 s after the notice: active, with the normal threshold.
        clock.advance(600_000);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
        assert_eq!(
            source.idle_thresholds.lock().unwrap().last(),
            Some(&300_000)
        );

        // 61 s of quiet after that input is not idle.
        clock.advance(61_000);
        source.set_idle_ms(Some(61_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
    }

    #[test]
    fn input_after_30_seconds_keeps_the_first_idle_bound_on_sampled_reads() {
        wake_then_input_after_thirty_seconds(false);
    }

    #[test]
    fn input_after_30_seconds_keeps_the_first_idle_bound_on_watch_events() {
        wake_then_input_after_thirty_seconds(true);
    }

    #[test]
    fn an_early_wake_reset_does_not_hide_later_input() {
        let temp = barge::testing::TempDir::new("barged-presence-early-wake").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_200_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        clock.advance(10_000);
        source.set_idle_ms(Some(1_210_000));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();

        // Wake reset half a second after resume: proven, still idle.
        clock.advance(500);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Idle);

        // Input ten seconds after resume is ambiguous: active.
        clock.advance(9_500);
        source.set_idle_ms(Some(0));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);
    }

    #[test]
    fn active_idle_inhibitor_with_long_input_idle_gives_active_inhibitor() {
        let temp = barge::testing::TempDir::new("barged-presence-inhibitor").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(3_000_000, 100_000));
        // Input has been idle for 20 minutes (controller gaming).
        let source = Arc::new(FakeSource::new(Some(20 * 60 * 1000)));
        source.inhibited.store(true, Ordering::SeqCst);

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();

        let doc = read_doc(&out);
        assert_eq!(doc.state, PresenceState::Active);
        assert_eq!(doc.source, SOURCE_INHIBITOR);

        // When the inhibitor drops while input is still idle, state becomes Idle.
        clock.advance(1_000);
        source.inhibited.store(false, Ordering::SeqCst);
        monitor
            .handle_event(PresenceEvent::InhibitorChanged(false))
            .unwrap();
        let after = read_doc(&out);
        assert_eq!(after.state, PresenceState::Idle);
        assert_eq!(after.source, SOURCE_IDLE_MONITOR);
    }

    #[test]
    fn unavailable_idle_monitor_falls_back_to_logind_and_clears_unknown() {
        let temp = barge::testing::TempDir::new("barged-presence-fallback").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(4_000_000, 200_000));
        let source = Arc::new(FakeSource::new(None));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        // Locked session is known from logind even without Mutter.
        monitor.init(SessionState::Locked).unwrap();
        let doc = read_doc(&out);
        assert_eq!(doc.state, PresenceState::Locked);
        assert_eq!(doc.source, SOURCE_LOGIND);

        // Unlocking without an idle monitor or inhibitor is unknown -> file removed.
        clock.advance(1_000);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
            .unwrap();
        assert!(!out.exists());

        // An idle inhibitor while Mutter is unavailable still reports Active (inhibitor).
        clock.advance(1_000);
        source.inhibited.store(true, Ordering::SeqCst);
        monitor
            .handle_event(PresenceEvent::InhibitorChanged(true))
            .unwrap();
        let inhibited = read_doc(&out);
        assert_eq!(inhibited.state, PresenceState::Active);
        assert_eq!(inhibited.source, SOURCE_INHIBITOR);
    }

    #[test]
    fn failed_idle_watch_registration_falls_back_to_logind_even_when_idle_query_succeeds() {
        let temp = barge::testing::TempDir::new("barged-presence-watch-fail").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(4_500_000, 220_000));
        // GetIdletime succeeds (< 5m), but AddIdleWatch fails: helper must
        // fall back to logind (unknown when unlocked, locked when locked).
        let source = Arc::new(FakeSource::new(Some(1_000)));
        source.fail_idle_watch.store(true, Ordering::SeqCst);

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        assert!(!out.exists());

        clock.advance(1_000);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
            .unwrap();
        let locked = read_doc(&out);
        assert_eq!(locked.state, PresenceState::Locked);
        assert_eq!(locked.source, SOURCE_LOGIND);

        // If the watch starts working when the monitor comes back, active is published.
        clock.advance(1_000);
        source.fail_idle_watch.store(false, Ordering::SeqCst);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::ActiveGraphical))
            .unwrap();
        assert!(!out.exists());
        monitor
            .handle_event(PresenceEvent::IdleMonitorAvailable(true))
            .unwrap();
        let active = read_doc(&out);
        assert_eq!(active.state, PresenceState::Active);
        assert_eq!(active.source, SOURCE_IDLE_MONITOR);
    }

    #[test]
    fn refresh_event_and_interval_detect_idle_and_inhibitor_without_extra_writes() {
        let temp = barge::testing::TempDir::new("barged-presence-refresh").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(5_000_000, 300_000));
        let source = Arc::new(FakeSource::new(Some(10_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone())
            .with_refresh_interval(Some(Duration::from_secs(15)));
        monitor.init(SessionState::ActiveGraphical).unwrap();
        let first_inode = inode(&out);

        // Next wait tracks remaining time to 5m threshold (~290s).
        let (wait, refresh) = monitor.next_wait();
        assert_eq!(wait, Duration::from_secs(290));
        assert!(refresh);

        // Refresh while still active does not rewrite.
        clock.advance(60_000);
        source.set_idle_ms(Some(70_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(inode(&out), first_inode);

        // Refresh once past 5m threshold flips to Idle.
        clock.advance(230_000);
        source.set_idle_ms(Some(300_000));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        let idle = read_doc(&out);
        assert_eq!(idle.state, PresenceState::Idle);
        assert_eq!(idle.source, SOURCE_IDLE_MONITOR);

        // While idle, next_wait is capped at the refresh interval (15s).
        let (wait, refresh) = monitor.next_wait();
        assert_eq!(wait, Duration::from_secs(15));
        assert!(refresh);

        // Returning user input flips Idle -> Active on the next Refresh.
        clock.advance(15_000);
        source.set_idle_ms(Some(500));
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        let active = read_doc(&out);
        let active_inode = inode(&out);
        assert_eq!(active.state, PresenceState::Active);
        assert_eq!(active.source, SOURCE_IDLE_MONITOR);

        // Acquiring a display assertion while already Active changes only the
        // source in memory (no file rewrite), while still engaging the 15s cap;
        // dropping it later while HID-idle flips back to Idle.
        clock.advance(100_000);
        source.set_idle_ms(Some(310_000));
        source.inhibited.store(true, Ordering::SeqCst);
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        assert_eq!(inode(&out), active_inode);
        let still_active = read_doc(&out);
        assert_eq!(still_active.state, PresenceState::Active);
        assert_eq!(still_active.source, SOURCE_IDLE_MONITOR);
        assert_eq!(monitor.next_wait(), (Duration::from_secs(15), true));

        clock.advance(15_000);
        source.inhibited.store(false, Ordering::SeqCst);
        monitor.handle_event(PresenceEvent::Refresh).unwrap();
        let dropped = read_doc(&out);
        assert_eq!(dropped.state, PresenceState::Idle);
        assert_eq!(dropped.source, SOURCE_IDLE_MONITOR);

        // When locked, next_wait waits for the full heartbeat (5m).
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::Locked))
            .unwrap();
        let (wait, refresh) = monitor.next_wait();
        assert_eq!(wait, PRESENCE_HEARTBEAT_INTERVAL);
        assert!(!refresh);
    }

    #[test]
    fn unchanged_state_does_not_rewrite_on_source_change_until_heartbeat() {
        let temp = barge::testing::TempDir::new("barged-presence-source-only").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(6_000_000, 400_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        let initial_inode = inode(&out);
        assert_eq!(read_doc(&out).source, SOURCE_IDLE_MONITOR);

        // Toggling inhibitors while Active changes source in memory only — no writes.
        for inhibited in [true, false, true] {
            clock.advance(5_000);
            source.inhibited.store(inhibited, Ordering::SeqCst);
            monitor
                .handle_event(PresenceEvent::InhibitorChanged(inhibited))
                .unwrap();
            assert_eq!(inode(&out), initial_inode);
            let on_disk = read_doc(&out);
            assert_eq!(on_disk.state, PresenceState::Active);
            assert_eq!(on_disk.source, SOURCE_IDLE_MONITOR);
            assert_eq!(on_disk.refreshed_at_unix_ms, 6_000_000);
        }

        // At the next heartbeat, the permitted write refreshes timestamp and
        // flushes the latest in-memory source while keeping since_unix_ms.
        clock.advance(285_000);
        monitor.tick_heartbeat().unwrap();
        let hb_inode = inode(&out);
        assert_ne!(hb_inode, initial_inode);
        let hb_doc = read_doc(&out);
        assert_eq!(hb_doc.state, PresenceState::Active);
        assert_eq!(hb_doc.since_unix_ms, 6_000_000);
        assert_eq!(hb_doc.refreshed_at_unix_ms, 6_300_000);
        assert_eq!(hb_doc.source, SOURCE_INHIBITOR);

        // Same while Idle: resume_grace -> idle_monitor -> logind never rewrites
        // while the state stays Idle, until a heartbeat runs.
        clock.advance(5_000);
        source.inhibited.store(false, Ordering::SeqCst);
        monitor
            .handle_event(PresenceEvent::InhibitorChanged(false))
            .unwrap();
        assert_eq!(inode(&out), hb_inode);
        source.set_idle_ms(Some(0));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        let idle_inode = inode(&out);
        assert_ne!(idle_inode, hb_inode);
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

        clock.advance(300_000);
        source.set_idle_ms(Some(300_000));
        monitor
            .handle_event(PresenceEvent::IdleThresholdReached)
            .unwrap();
        assert_eq!(inode(&out), idle_inode);
        assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

        clock.advance(5_000);
        monitor
            .handle_event(PresenceEvent::SessionChanged(SessionState::Inactive))
            .unwrap();
        assert_eq!(inode(&out), idle_inode);
        assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);

        monitor.tick_heartbeat().unwrap();
        assert_ne!(inode(&out), idle_inode);
        let idle_hb = read_doc(&out);
        assert_eq!(idle_hb.state, PresenceState::Idle);
        assert_eq!(idle_hb.since_unix_ms, 6_305_000);
        assert_eq!(idle_hb.source, SOURCE_LOGIND);
    }

    #[test]
    fn read_presence_dir_handles_active_idle_stale_missing_and_multi_user() {
        let temp = barge::testing::TempDir::new("barged-presence-read").unwrap();
        let missing = temp.path().join("does-not-exist");
        assert_eq!(
            read_presence_dir(&missing, 1_000_000, 600),
            UserActivity::unknown()
        );
        assert_eq!(
            read_presence_dir(temp.path(), 1_000_000, 600),
            UserActivity::unknown()
        );

        let write_user = |name: &str, state: PresenceState, refreshed_at_unix_ms: u64| {
            write_presence_atomic(
                &temp.child(name),
                &PresenceDocument {
                    schema: PRESENCE_SCHEMA.to_string(),
                    state,
                    since_unix_ms: 900_000,
                    refreshed_at_unix_ms,
                    source: SOURCE_IDLE_MONITOR.to_string(),
                },
            )
            .unwrap();
        };

        // Fresh idle file -> inactive with presence_file source.
        write_user("tom.json", PresenceState::Idle, 950_000);
        assert_eq!(
            read_presence_dir(temp.path(), 1_000_000, 600),
            UserActivity {
                user_active: Some(false),
                source: UserActivitySource::PresenceFile,
            }
        );

        // Fresh active file -> active with presence_file source.
        write_user("tom.json", PresenceState::Active, 950_000);
        assert_eq!(
            read_presence_dir(temp.path(), 1_000_000, 600),
            UserActivity {
                user_active: Some(true),
                source: UserActivitySource::PresenceFile,
            }
        );

        // Stale file (> 600s old) -> unknown.
        assert_eq!(
            read_presence_dir(temp.path(), 950_000 + 600_001, 600),
            UserActivity::unknown()
        );

        // Multiple users: one idle, one active -> active wins.
        write_user("tom.json", PresenceState::Idle, 990_000);
        write_user("guest.json", PresenceState::Active, 995_000);
        assert_eq!(
            read_presence_dir(temp.path(), 1_000_000, 600),
            UserActivity {
                user_active: Some(true),
                source: UserActivitySource::PresenceFile,
            }
        );

        // Multiple users: stale active + fresh idle -> fresh idle wins.
        write_user("guest.json", PresenceState::Active, 100_000);
        assert_eq!(
            read_presence_dir(temp.path(), 1_000_000, 600),
            UserActivity {
                user_active: Some(false),
                source: UserActivitySource::PresenceFile,
            }
        );
    }
}
