//! `barged`: the machine daemon. It answers `barge machine status`, performs
//! sleep, restart and shutdown, and (when `runs.enabled` is configured) runs
//! platform commands in Barge build areas for allowlisted tailnet nodes or
//! paired LAN clients.
//!
//! Six pieces sit behind seams so tests never need real OS services:
//! [`PeerLookup`] resolves Tailscale callers, [`PowerBackend`] runs logind
//! actions on Linux, [`Clock`] supplies time and deadlines, [`NetworkLookup`]
//! reads interface MAC and broadcast, [`MdnsAdvertiser`] registers
//! `_barged._tcp` with Avahi on Linux, and [`PairingNotifier`] sends desktop
//! notifications with Approve/Deny actions. Remote runs execute explicit argv
//! directly (never a shell) as `barged`'s own unprivileged user inside Barge
//! areas on a registered volume.

use std::fmt;

pub mod config;
#[cfg(target_os = "linux")]
pub mod daemon_identity;
pub(crate) mod idle_suspend;
pub mod mdns;
pub mod net;
pub mod notify;
pub mod pairing;
pub mod peer;
pub mod power;
pub mod presence;
pub mod runs;
pub mod server;
pub mod state;
pub mod tailnet;

pub use config::{
    AuthMode, Config, ControlConfig, PowerConfig, PresenceConfig, RunsConfig, Serving,
    TailnetListen, TailscaleConfig, DEFAULT_IDLE_SUSPEND_AFTER_S, DEFAULT_KEEP_AWAKE_AFTER_S,
    DEFAULT_PRESENCE_MAX_AGE_S, DEFAULT_RUN_LOG_RETENTION_S, MAX_IDLE_SUSPEND_AFTER_S,
    MAX_KEEP_AWAKE_AFTER_S,
};
#[cfg(target_os = "linux")]
pub use mdns::AvahiAdvertiser;
#[cfg(not(target_os = "linux"))]
pub use mdns::UnavailableMdns;
pub use mdns::{MdnsAdvertiser, MdnsRegistration, ServiceAdvertisement};
pub use net::{InterfaceInfo, NetworkLookup, SystemNetworkLookup};
#[cfg(target_os = "linux")]
pub use notify::DesktopNotifier;
#[cfg(not(target_os = "linux"))]
pub use notify::NoopNotifier;
pub use notify::{ActionCallback, PairAction, PairNotification, PairOutcome, PairingNotifier};
pub use pairing::{PairDecisionError, PairStartError, PairingStore, PAIR_TTL_MS};
#[cfg(unix)]
pub use peer::TailscaleLookup;
pub use peer::{Allowlist, PeerError, PeerLookup, PeerNode};
#[cfg(target_os = "linux")]
pub use power::Logind;
#[cfg(not(target_os = "linux"))]
pub use power::Unavailable;
pub use power::{
    logind_method, Clock, IdleInhibitor, PowerBackend, PowerController, PowerTransition,
    RequestError, Settled, SystemClock, TransitionEnd, UserActivity,
};
pub use presence::{
    read_presence_activity, read_presence_desk, read_presence_dir, run_presence_helper,
    write_presence_atomic, DeskReading, IdleSource, InhibitorSource, MonotonicSystemClock,
    PresenceClock, PresenceDocument, PresenceEvent, PresenceMonitor, PresenceState, SessionState,
    PRESENCE_HEARTBEAT_INTERVAL, PRESENCE_SCHEMA,
};
pub use runs::exec::HostEnv;
pub use runs::{RunError, RunManager};
pub use server::{Daemon, LoadProbe, SystemLoadProbe};
pub use state::{ClientRecord, DaemonState, LEGACY_CLIENT_ID};
pub use tailnet::{TailnetSelf, TailnetStatus, TailscaleStatus, Timing};

/// The daemon's error: a message naming what failed.
#[derive(Debug)]
pub struct Error {
    message: String,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Make this process non-dumpable on Linux (`PR_SET_DUMPABLE=0`), so same-uid
/// processes cannot read its memory or its `/proc/<pid>` entries whatever
/// `ptrace_scope` says. Native runs under `runs.isolation: "unit"` depend on it
/// for the `/proc/<barged>/root` denial.
#[cfg(target_os = "linux")]
pub fn disable_dumping() -> std::io::Result<()> {
    // SAFETY: `prctl(PR_SET_DUMPABLE, 0)` only changes this process's own
    // dumpable attribute and takes no pointers.
    let rc = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
