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
    Clock, ResumeObservation, ResumeTracker, SystemClock, UserActivity, RESUME_IDLE_SLACK_MS,
    USER_ACTIVE_IDLE_THRESHOLD_MS,
};
use crate::{Error, Result};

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
#[serde(deny_unknown_fields)]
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
/// desktops (KDE, wlroots, X11) can be added without changing the presence file
/// format or core state machine.
pub trait PresenceSource: Send + Sync {
    /// Current input idle time in milliseconds, or `None` when the desktop idle
    /// monitor is unavailable (falling back to logind per barge#176).
    fn idle_time_ms(&self) -> Option<u64>;

    /// Arm the one-shot watch for the next user-input activity event.
    fn arm_user_active_watch(&self) -> Result<()>;

    /// Whether an active idle inhibitor (desktop session manager or user
    /// logind `idle` block inhibitor) is held.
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
    /// logind session state (`LockedHint`, `Active`, or session list) changed.
    SessionChanged(SessionState),
    /// logind emitted `PrepareForSleep(starting)`.
    PrepareForSleep {
        starting: bool,
        monotonic: Option<Duration>,
    },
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
    session: SessionState,
    idle_monitor_available: bool,
    input_active: Option<bool>,
    inhibited: bool,
    in_resume_grace: bool,
    resume: ResumeTracker,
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
            session: SessionState::Unknown,
            idle_monitor_available: false,
            input_active: None,
            inhibited: false,
            in_resume_grace: false,
            resume: ResumeTracker::default(),
            published: None,
        }
    }

    /// Override the liveness heartbeat interval (tests use shorter durations
    /// with a fake clock).
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    /// Sample initial desktop and logind state and write the initial presence
    /// file when the state is known.
    pub fn init(&mut self, initial_session: SessionState) -> Result<()> {
        self.session = initial_session;
        self.inhibited = self.source.is_idle_inhibited();
        self.refresh_from_idle_query();
        self.sync_file()
    }

    /// Apply one event from a D-Bus watch or test injector, writing only if
    /// the presence state changed.
    pub fn handle_event(&mut self, event: PresenceEvent) -> Result<()> {
        match event {
            PresenceEvent::IdleThresholdReached => {
                self.idle_monitor_available = true;
                self.input_active = Some(false);
                self.in_resume_grace = false;
                if self.source.arm_user_active_watch().is_err() {
                    self.idle_monitor_available = false;
                    self.input_active = None;
                }
            }
            PresenceEvent::UserActive => {
                self.idle_monitor_available = true;
                self.classify_user_active_event();
            }
            PresenceEvent::IdleMonitorAvailable(available) => {
                self.idle_monitor_available = available;
                if available {
                    self.refresh_from_idle_query();
                } else {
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
                if entered_active_graphical && self.idle_monitor_available {
                    self.refresh_from_idle_query();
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
                        self.input_active = Some(false);
                        self.in_resume_grace = true;
                        if self.source.arm_user_active_watch().is_err() {
                            self.idle_monitor_available = false;
                            self.input_active = None;
                            self.in_resume_grace = false;
                        }
                    }
                }
            }
            PresenceEvent::Stop => return Ok(()),
        }
        self.sync_file()
    }

    /// Refresh `refreshed_at_unix_ms` when at least `heartbeat_interval` has
    /// elapsed since the last write.
    pub fn tick_heartbeat(&mut self) -> Result<()> {
        let Some(current) = self.published.as_mut() else {
            return Ok(());
        };
        let now = self.clock.now_unix_ms();
        let interval_ms = u64::try_from(self.heartbeat_interval.as_millis()).unwrap_or(u64::MAX);
        if now.saturating_sub(current.refreshed_at_unix_ms) >= interval_ms {
            current.refreshed_at_unix_ms = now;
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
        match fs::remove_file(&self.output) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::new(format!(
                "cannot remove presence file {}: {e}",
                self.output.display()
            ))),
        }
    }

    /// Block on `rx` with zero polling, waking only on events or the heartbeat
    /// deadline.
    pub fn run_loop(&mut self, rx: &mpsc::Receiver<PresenceEvent>) -> Result<()> {
        loop {
            let wait = self.next_heartbeat_wait();
            match rx.recv_timeout(wait) {
                Ok(PresenceEvent::Stop) => break,
                Ok(event) => self.handle_event(event)?,
                Err(mpsc::RecvTimeoutError::Timeout) => self.tick_heartbeat()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.cleanup()
    }

    /// Last written presence document, if any.
    pub fn published(&self) -> Option<&PresenceDocument> {
        self.published.as_ref()
    }

    fn refresh_from_idle_query(&mut self) {
        let Some(idle_ms) = self.source.idle_time_ms() else {
            self.idle_monitor_available = false;
            self.input_active = None;
            self.in_resume_grace = false;
            return;
        };
        self.idle_monitor_available = true;
        let resume = self.resume_observation();
        if let ResumeObservation::Unavailable = resume {
            self.input_active = None;
            self.in_resume_grace = false;
            return;
        }
        if let ResumeObservation::Since(elapsed) = resume {
            let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            if idle_ms >= elapsed_ms.saturating_sub(RESUME_IDLE_SLACK_MS) {
                self.input_active = Some(false);
                self.in_resume_grace = true;
                if self.source.arm_user_active_watch().is_err() {
                    self.idle_monitor_available = false;
                    self.input_active = None;
                    self.in_resume_grace = false;
                }
                return;
            }
        }
        self.in_resume_grace = false;
        if idle_ms >= USER_ACTIVE_IDLE_THRESHOLD_MS {
            self.input_active = Some(false);
            if self.source.arm_user_active_watch().is_err() {
                self.idle_monitor_available = false;
                self.input_active = None;
            }
        } else {
            self.input_active = Some(true);
        }
    }

    fn classify_user_active_event(&mut self) {
        match self.resume_observation() {
            ResumeObservation::Unavailable => {
                self.input_active = None;
                self.in_resume_grace = false;
            }
            ResumeObservation::Since(elapsed) => {
                let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
                let idle_ms = self.source.idle_time_ms().unwrap_or(0);
                if idle_ms >= elapsed_ms.saturating_sub(RESUME_IDLE_SLACK_MS) {
                    self.input_active = Some(false);
                    self.in_resume_grace = true;
                    if self.source.arm_user_active_watch().is_err() {
                        self.idle_monitor_available = false;
                        self.input_active = None;
                        self.in_resume_grace = false;
                    }
                } else {
                    self.input_active = Some(true);
                    self.in_resume_grace = false;
                }
            }
            ResumeObservation::NotSeen => {
                self.input_active = Some(true);
                self.in_resume_grace = false;
            }
        }
    }

    fn resume_observation(&self) -> ResumeObservation {
        match self.clock.monotonic() {
            Some(monotonic) => self.resume.observation(monotonic),
            None => ResumeObservation::Unavailable,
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
            if self.published.is_some() {
                self.cleanup()?;
            }
            return Ok(());
        };
        let now = self.clock.now_unix_ms();
        let unchanged = self
            .published
            .as_ref()
            .is_some_and(|doc| doc.state == state && doc.source == source);
        if unchanged {
            return Ok(());
        }
        let since_unix_ms = self
            .published
            .as_ref()
            .filter(|doc| doc.state == state)
            .map_or(now, |doc| doc.since_unix_ms);
        let doc = PresenceDocument {
            schema: PRESENCE_SCHEMA.to_string(),
            state,
            since_unix_ms,
            refreshed_at_unix_ms: now,
            source: source.to_string(),
        };
        write_presence_atomic(&self.output, &doc)?;
        self.published = Some(doc);
        Ok(())
    }
}

/// Run `barged presence --output <path>` on this platform until `stop_rx`
/// triggers or the bus disconnects.
#[cfg(target_os = "linux")]
pub fn run_presence_helper(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
    linux::run(output, stop_rx)
}

/// Non-Linux builds do not have GNOME/logind session buses.
#[cfg(not(target_os = "linux"))]
pub fn run_presence_helper(_output: &Path, _stop_rx: mpsc::Receiver<()>) -> Result<()> {
    Err(Error::new(format!(
        "barged presence helper requires Linux (GNOME/logind session bus); {} is not supported",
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

    use zbus::blocking::{Connection, MessageIterator};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue};
    use zbus::MatchRule;

    use super::{
        MonotonicSystemClock, PresenceClock, PresenceEvent, PresenceMonitor, PresenceSource,
        SessionState,
    };
    use crate::power::{clock_time, USER_ACTIVE_IDLE_THRESHOLD_MS};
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

    #[derive(Debug, Default)]
    struct WatchIds {
        idle_watch_id: Option<u32>,
        active_watch_id: Option<u32>,
    }

    struct LinuxPresenceSource {
        session_conn: Connection,
        system_conn: Connection,
        own_uid: u32,
        watches: Mutex<WatchIds>,
    }

    impl LinuxPresenceSource {
        fn register_idle_watch(&self) -> bool {
            let mut watches = self
                .watches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watches.idle_watch_id = None;
            watches.active_watch_id = None;
            let Ok(reply) = self.session_conn.call_method(
                Some(MUTTER_IDLE_BUS),
                MUTTER_IDLE_PATH,
                Some(MUTTER_IDLE_IFACE),
                "AddIdleWatch",
                &(USER_ACTIVE_IDLE_THRESHOLD_MS,),
            ) else {
                return false;
            };
            let Ok(id) = reply.body().deserialize::<u32>() else {
                return false;
            };
            watches.idle_watch_id = Some(id);
            true
        }

        fn gnome_idle_inhibited(&self) -> bool {
            let Ok(reply) = self.session_conn.call_method(
                Some(SESSION_MANAGER_BUS),
                SESSION_MANAGER_PATH,
                Some(SESSION_MANAGER_IFACE),
                "IsInhibited",
                &(SESSION_MANAGER_INHIBIT_IDLE,),
            ) else {
                return false;
            };
            reply.body().deserialize::<bool>().unwrap_or(false)
        }

        fn logind_idle_inhibited(&self) -> bool {
            type InhibitorRow = (String, String, String, String, u32, u32);
            let Ok(reply) = self.system_conn.call_method(
                Some(LOGIND_BUS),
                LOGIND_PATH,
                Some(LOGIND_MANAGER_IFACE),
                "ListInhibitors",
                &(),
            ) else {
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

    impl PresenceSource for LinuxPresenceSource {
        fn idle_time_ms(&self) -> Option<u64> {
            let reply = self
                .session_conn
                .call_method(
                    Some(MUTTER_IDLE_BUS),
                    MUTTER_IDLE_PATH,
                    Some(MUTTER_IDLE_IFACE),
                    "GetIdletime",
                    &(),
                )
                .ok()?;
            reply.body().deserialize::<u64>().ok()
        }

        fn arm_user_active_watch(&self) -> Result<()> {
            let mut watches = self
                .watches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if watches.active_watch_id.is_some() {
                return Ok(());
            }
            let reply = self
                .session_conn
                .call_method(
                    Some(MUTTER_IDLE_BUS),
                    MUTTER_IDLE_PATH,
                    Some(MUTTER_IDLE_IFACE),
                    "AddUserActiveWatch",
                    &(),
                )
                .map_err(|e| Error::new(format!("Mutter AddUserActiveWatch failed: {e}")))?;
            let id: u32 = reply
                .body()
                .deserialize()
                .map_err(|e| Error::new(format!("invalid Mutter watch ID: {e}")))?;
            watches.active_watch_id = Some(id);
            Ok(())
        }

        fn is_idle_inhibited(&self) -> bool {
            self.gnome_idle_inhibited() || self.logind_idle_inhibited()
        }
    }

    pub(super) fn run(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
        // SAFETY: geteuid has no preconditions and returns this process's effective UID.
        let own_uid = unsafe { libc::geteuid() };
        let session_query = Connection::session()
            .map_err(|e| Error::new(format!("cannot reach the session D-Bus: {e}")))?;
        let system_query = Connection::system()
            .map_err(|e| Error::new(format!("cannot reach the system D-Bus: {e}")))?;
        let session_signals = Connection::session()
            .map_err(|e| Error::new(format!("cannot subscribe to the session D-Bus: {e}")))?;
        let system_signals = Connection::system()
            .map_err(|e| Error::new(format!("cannot subscribe to the system D-Bus: {e}")))?;

        add_session_rules(&session_signals)?;
        add_system_rules(&system_signals)?;

        let source = Arc::new(LinuxPresenceSource {
            session_conn: session_query,
            system_conn: system_query.clone(),
            own_uid,
            watches: Mutex::new(WatchIds::default()),
        });
        let _mutter_registered = source.register_idle_watch();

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
            session_signals,
            Arc::clone(&source),
            tx.clone(),
            Arc::clone(&stopping),
        )?;
        spawn_system_watcher(
            system_signals,
            system_query.clone(),
            Arc::clone(&source),
            own_uid,
            tx,
            stopping,
        )?;

        let clock: Arc<dyn PresenceClock> = Arc::new(MonotonicSystemClock::default());
        let mut monitor = PresenceMonitor::new(output, source, clock);
        let initial_session = query_logind_session(&system_query, own_uid);
        monitor.init(initial_session)?;
        monitor.run_loop(&rx)
    }

    fn add_session_rules(conn: &Connection) -> Result<()> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn)
            .map_err(|e| Error::new(format!("cannot reach session bus match rules: {e}")))?;
        let rules = [
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(MUTTER_IDLE_BUS)
                .and_then(|b| b.interface(MUTTER_IDLE_IFACE))
                .and_then(|b| b.member("WatchFired"))
                .and_then(|b| b.path(MUTTER_IDLE_PATH))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build Mutter watch rule: {e}")))?,
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(SESSION_MANAGER_BUS)
                .and_then(|b| b.interface(SESSION_MANAGER_IFACE))
                .and_then(|b| b.member("InhibitorAdded"))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build InhibitorAdded rule: {e}")))?,
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(SESSION_MANAGER_BUS)
                .and_then(|b| b.interface(SESSION_MANAGER_IFACE))
                .and_then(|b| b.member("InhibitorRemoved"))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build InhibitorRemoved rule: {e}")))?,
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.freedesktop.DBus")
                .and_then(|b| b.interface("org.freedesktop.DBus"))
                .and_then(|b| b.member("NameOwnerChanged"))
                .and_then(|b| b.add_arg(MUTTER_IDLE_BUS))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build NameOwnerChanged rule: {e}")))?,
        ];
        for rule in rules {
            dbus.add_match_rule(rule)
                .map_err(|e| Error::new(format!("cannot add session D-Bus match rule: {e}")))?;
        }
        Ok(())
    }

    fn add_system_rules(conn: &Connection) -> Result<()> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn)
            .map_err(|e| Error::new(format!("cannot reach system bus match rules: {e}")))?;
        let rules = [
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(LOGIND_BUS)
                .and_then(|b| b.interface(LOGIND_MANAGER_IFACE))
                .and_then(|b| b.member("PrepareForSleep"))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build PrepareForSleep rule: {e}")))?,
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(LOGIND_BUS)
                .and_then(|b| b.interface(LOGIND_MANAGER_IFACE))
                .and_then(|b| b.member("SessionNew"))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build SessionNew rule: {e}")))?,
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(LOGIND_BUS)
                .and_then(|b| b.interface(LOGIND_MANAGER_IFACE))
                .and_then(|b| b.member("SessionRemoved"))
                .map(|b| b.build())
                .map_err(|e| Error::new(format!("cannot build SessionRemoved rule: {e}")))?,
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(LOGIND_BUS)
                .and_then(|b| b.interface(DBUS_PROPS_IFACE))
                .and_then(|b| b.member("PropertiesChanged"))
                .map(|b| b.build())
                .map_err(|e| {
                    Error::new(format!("cannot build logind PropertiesChanged rule: {e}"))
                })?,
        ];
        for rule in rules {
            dbus.add_match_rule(rule)
                .map_err(|e| Error::new(format!("cannot add system D-Bus match rule: {e}")))?;
        }
        Ok(())
    }

    fn spawn_session_watcher(
        conn: Connection,
        source: Arc<LinuxPresenceSource>,
        tx: mpsc::Sender<PresenceEvent>,
        stopping: Arc<AtomicBool>,
    ) -> Result<()> {
        let messages = MessageIterator::from(&conn);
        thread::Builder::new()
            .name("barged-presence-session".to_string())
            .spawn(move || {
                for message in messages {
                    if stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(message) = message else {
                        break;
                    };
                    let header = message.header();
                    let (Some(iface), Some(member)) = (header.interface(), header.member()) else {
                        continue;
                    };
                    match (iface.as_str(), member.as_str()) {
                        (MUTTER_IDLE_IFACE, "WatchFired") => {
                            if let Ok(id) = message.body().deserialize::<u32>() {
                                let event = {
                                    let mut watches = source
                                        .watches
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if watches.idle_watch_id == Some(id) {
                                        Some(PresenceEvent::IdleThresholdReached)
                                    } else if watches.active_watch_id == Some(id) {
                                        watches.active_watch_id = None;
                                        Some(PresenceEvent::UserActive)
                                    } else {
                                        None
                                    }
                                };
                                if let Some(event) = event {
                                    let _ = tx.send(event);
                                }
                            }
                        }
                        (SESSION_MANAGER_IFACE, "InhibitorAdded" | "InhibitorRemoved") => {
                            let _ = tx
                                .send(PresenceEvent::InhibitorChanged(source.is_idle_inhibited()));
                        }
                        ("org.freedesktop.DBus", "NameOwnerChanged") => {
                            if let Ok((name, _old, new_owner)) =
                                message.body().deserialize::<(String, String, String)>()
                            {
                                if name == MUTTER_IDLE_BUS {
                                    let available =
                                        !new_owner.is_empty() && source.register_idle_watch();
                                    let _ = tx.send(PresenceEvent::IdleMonitorAvailable(available));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !stopping.load(Ordering::SeqCst) {
                    let _ = tx.send(PresenceEvent::IdleMonitorAvailable(false));
                }
            })
            .map_err(|e| Error::new(format!("cannot start session presence watcher: {e}")))?;
        Ok(())
    }

    fn spawn_system_watcher(
        conn: Connection,
        query_conn: Connection,
        source: Arc<LinuxPresenceSource>,
        own_uid: u32,
        tx: mpsc::Sender<PresenceEvent>,
        stopping: Arc<AtomicBool>,
    ) -> Result<()> {
        let messages = MessageIterator::from(&conn);
        thread::Builder::new()
            .name("barged-presence-logind".to_string())
            .spawn(move || {
                for message in messages {
                    if stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(message) = message else {
                        break;
                    };
                    let header = message.header();
                    let (Some(iface), Some(member)) = (header.interface(), header.member()) else {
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
                            let _ = tx.send(PresenceEvent::SessionChanged(query_logind_session(
                                &query_conn,
                                own_uid,
                            )));
                        }
                        (DBUS_PROPS_IFACE, "PropertiesChanged") => {
                            if let Ok((changed_iface, changed, invalidated)) = message
                                .body()
                                .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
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
            })
            .map_err(|e| Error::new(format!("cannot start logind presence watcher: {e}")))?;
        Ok(())
    }

    fn query_logind_session(connection: &Connection, own_uid: u32) -> SessionState {
        type SessionRow = (String, u32, String, String, OwnedObjectPath);
        let Ok(reply) = connection.call_method(
            Some(LOGIND_BUS),
            LOGIND_PATH,
            Some(LOGIND_MANAGER_IFACE),
            "ListSessions",
            &(),
        ) else {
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
            let Ok(props_reply) = connection.call_method(
                Some(LOGIND_BUS),
                path.as_str(),
                Some(DBUS_PROPS_IFACE),
                "GetAll",
                &(LOGIND_SESSION_IFACE,),
            ) else {
                saw_unknown = true;
                continue;
            };
            let Ok(props): std::result::Result<HashMap<String, OwnedValue>, _> =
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
    }

    impl FakeSource {
        fn new(idle_ms: Option<u64>) -> Self {
            Self {
                idle_ms: Mutex::new(idle_ms),
                inhibited: AtomicBool::new(false),
                armed_count: AtomicUsize::new(0),
            }
        }

        fn set_idle_ms(&self, value: Option<u64>) {
            *self.idle_ms.lock().unwrap() = value;
        }
    }

    impl PresenceSource for FakeSource {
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
    }

    #[test]
    fn user_active_inside_resume_grace_window_is_ignored() {
        let temp = barge::testing::TempDir::new("barged-presence-resume").unwrap();
        let out = temp.child("tom.json");
        let clock = Arc::new(FakeClock::new(2_000_000, 50_000));
        let source = Arc::new(FakeSource::new(Some(1_000)));

        let mut monitor = PresenceMonitor::new(out.clone(), source.clone(), clock.clone());
        monitor.init(SessionState::ActiveGraphical).unwrap();
        assert_eq!(read_doc(&out).state, PresenceState::Active);

        // Machine resumes from sleep: idle resets to 0 -> ResumeGrace (Idle).
        clock.advance(5_000);
        source.set_idle_ms(Some(0));
        monitor
            .handle_event(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: clock.monotonic(),
            })
            .unwrap();
        let resume_doc = read_doc(&out);
        let resume_inode = inode(&out);
        assert_eq!(resume_doc.state, PresenceState::Idle);
        assert_eq!(resume_doc.source, SOURCE_RESUME_GRACE);
        assert_eq!(source.armed_count.load(Ordering::SeqCst), 1);

        // User-active watch fires 1s after resume (inside the 2s grace window):
        // ignored, state stays Idle (resume_grace), watch is re-armed, no rewrite.
        clock.advance(1_000);
        source.set_idle_ms(Some(1_000));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        assert_eq!(inode(&out), resume_inode);
        assert_eq!(read_doc(&out).state, PresenceState::Idle);
        assert_eq!(read_doc(&out).source, SOURCE_RESUME_GRACE);
        assert_eq!(source.armed_count.load(Ordering::SeqCst), 2);

        // After the grace window (>2s since resume), real input (idle_ms = 50ms)
        // transitions to Active (idle_monitor).
        clock.advance(4_000);
        source.set_idle_ms(Some(50));
        monitor.handle_event(PresenceEvent::UserActive).unwrap();
        let active_doc = read_doc(&out);
        assert_eq!(active_doc.state, PresenceState::Active);
        assert_eq!(active_doc.source, SOURCE_IDLE_MONITOR);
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
