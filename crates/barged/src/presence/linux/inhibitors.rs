//! Desktop and system idle inhibitors are independent of the chosen idle source.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use futures_lite::future::block_on;
use zbus::names::OwnedUniqueName;
use zbus::Connection;

use super::super::InhibitorSource;
use super::{bus, gnome, logind};
use crate::daemon_identity;

pub(super) const POWERDEVIL: &str = "org.kde.Solid.PowerManagement.PolicyAgent";
const POWERDEVIL_PATH: &str = "/org/kde/Solid/PowerManagement/PolicyAgent";
// KDE's ScreenSaver adaptor sends PowerDevil's RequiredPolicy::ChangeScreenSettings.
// https://github.com/KDE/powerdevil/blob/v6.3.6/daemon/powerdevilpolicyagent.h#L62-L66
const CHANGE_SCREEN_SETTINGS: u32 = 4;

fn kde_idle_inhibited(conn: &Connection, owner: &OwnedUniqueName) -> Option<bool> {
    let reply = block_on(conn.call_method(
        Some(owner.as_str()),
        POWERDEVIL_PATH,
        Some(POWERDEVIL),
        "HasInhibition",
        &(CHANGE_SCREEN_SETTINGS,),
    ))
    .ok()?;
    reply.body().deserialize().ok()
}

#[derive(Debug, Default)]
struct Snapshot {
    logind: Option<bool>,
    gnome: Option<bool>,
    kde: Option<bool>,
}

impl Snapshot {
    fn union(&self) -> bool {
        [self.logind, self.gnome, self.kde].contains(&Some(true))
    }

    fn available(&self) -> Vec<&'static str> {
        [
            ("logind", self.logind),
            ("GNOME SessionManager", self.gnome),
            ("KDE PowerDevil", self.kde),
        ]
        .into_iter()
        .filter_map(|(name, state)| state.map(|_| name))
        .collect()
    }
}

pub(super) struct Inhibitors {
    pub(super) system: Connection,
    pub(super) own_uid: u32,
    pub(super) session: Option<Connection>,
    /// Where the daemon records its identity, so its own locks are not read
    /// as the user's activity.
    identity_dir: PathBuf,
    snapshot: Mutex<Snapshot>,
    session_live: AtomicBool,
}

impl Inhibitors {
    pub(super) fn new(
        system: Connection,
        own_uid: u32,
        session: Option<Connection>,
        identity_dir: PathBuf,
    ) -> Self {
        Self {
            system,
            own_uid,
            session,
            identity_dir,
            snapshot: Mutex::default(),
            session_live: AtomicBool::new(false),
        }
    }

    pub(super) fn refresh(&self, session_live: bool) -> bool {
        self.session_live.store(session_live, Ordering::Relaxed);
        let session = self.session.as_ref().filter(|_| session_live);
        // Read per refresh, so a daemon restart is picked up without a restart
        // of the helper.
        let daemon = daemon_identity::read(&self.identity_dir);
        let snapshot = Snapshot {
            logind: logind::idle_inhibited(&self.system, self.own_uid, daemon),
            gnome: session.and_then(|conn| {
                gnome::idle_inhibited(conn, &bus::name_owner(conn, gnome::SESSION_MANAGER)?)
            }),
            kde: session
                .and_then(|conn| kde_idle_inhibited(conn, &bus::name_owner(conn, POWERDEVIL)?)),
        };
        let inhibited = snapshot.union();
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        inhibited
    }

    pub(super) fn available(&self) -> Vec<&'static str> {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .available()
    }
}

impl InhibitorSource for Inhibitors {
    fn refresh_idle_inhibited(&self) -> bool {
        self.refresh(self.session_live.load(Ordering::Relaxed))
    }

    fn is_idle_inhibited(&self) -> bool {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .union()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_available_provider_can_hold_presence_active() {
        for snapshot in [
            Snapshot {
                logind: Some(true),
                gnome: Some(false),
                kde: None,
            },
            Snapshot {
                logind: Some(false),
                gnome: Some(true),
                kde: Some(false),
            },
            Snapshot {
                logind: Some(false),
                gnome: None,
                kde: Some(true),
            },
            Snapshot {
                logind: Some(true),
                gnome: None,
                kde: Some(true),
            },
        ] {
            assert!(snapshot.union());
        }
        assert!(!Snapshot {
            logind: Some(false),
            gnome: None,
            kde: Some(false)
        }
        .union());
        assert!(!Snapshot::default().union());
    }
}
