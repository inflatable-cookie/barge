use futures_lite::future::block_on;
use zbus::{Connection, MatchRule};

use super::super::watches::{WatchBus, WatchRegistry};
use super::super::PresenceSource;
use super::LinuxPresenceSource;
use crate::{Error, Result};

pub(super) const MUTTER_IDLE_BUS: &str = "org.gnome.Mutter.IdleMonitor";
const MUTTER_IDLE_PATH: &str = "/org/gnome/Mutter/IdleMonitor/Core";
pub(super) const MUTTER_IDLE_IFACE: &str = "org.gnome.Mutter.IdleMonitor";
const SESSION_MANAGER_BUS: &str = "org.gnome.SessionManager";
const SESSION_MANAGER_PATH: &str = "/org/gnome/SessionManager";
pub(super) const SESSION_MANAGER_IFACE: &str = "org.gnome.SessionManager";
const SESSION_MANAGER_INHIBIT_IDLE: u32 = 8;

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
}

impl LinuxPresenceSource {
    pub(super) fn lock_watches(&self) -> std::sync::MutexGuard<'_, WatchRegistry> {
        self.watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn release_watches(&self) {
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

pub(super) fn add_session_rules(conn: &Connection) -> Result<()> {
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
