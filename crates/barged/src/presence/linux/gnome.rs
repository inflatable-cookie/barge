use std::sync::{Mutex, MutexGuard};

use futures_lite::future::block_on;
use zbus::names::OwnedUniqueName;
use zbus::{Connection, Message};

use super::super::watches::{WatchBus, WatchRegistry};
use super::super::{IdleSource, PresenceEvent};
use super::bus;
use crate::{Error, Result};

pub(super) const MUTTER_IDLE_BUS: &str = "org.gnome.Mutter.IdleMonitor";
const MUTTER_IDLE_PATH: &str = "/org/gnome/Mutter/IdleMonitor/Core";
pub(super) const MUTTER_IDLE_IFACE: &str = "org.gnome.Mutter.IdleMonitor";
pub(super) const SESSION_MANAGER: &str = "org.gnome.SessionManager";
const SESSION_MANAGER_PATH: &str = "/org/gnome/SessionManager";
const SESSION_MANAGER_INHIBIT_IDLE: u32 = 8;

/// Mutter's `IdleMonitor` calls on the helper's session connection.
pub(super) struct MutterIdle {
    connection: Connection,
    owner: OwnedUniqueName,
    watches: Mutex<WatchRegistry>,
}

impl WatchBus for MutterIdle {
    fn add_idle_watch(&self, threshold_ms: u64) -> Result<u32> {
        let reply = block_on(self.connection.call_method(
            Some(self.owner.as_str()),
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
        let reply = block_on(self.connection.call_method(
            Some(self.owner.as_str()),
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
        let _ = block_on(self.connection.call_method(
            Some(self.owner.as_str()),
            MUTTER_IDLE_PATH,
            Some(MUTTER_IDLE_IFACE),
            "RemoveWatch",
            &(id,),
        ));
    }
}

pub(super) fn idle_inhibited(conn: &Connection, owner: &OwnedUniqueName) -> Option<bool> {
    let reply = block_on(conn.call_method(
        Some(owner.as_str()),
        SESSION_MANAGER_PATH,
        Some(SESSION_MANAGER),
        "IsInhibited",
        &(SESSION_MANAGER_INHIBIT_IDLE,),
    ))
    .ok()?;
    reply.body().deserialize().ok()
}

impl MutterIdle {
    pub(super) fn connect(connection: &Connection) -> Option<Self> {
        let owner = bus::name_owner(connection, MUTTER_IDLE_BUS)?;
        Some(Self {
            connection: connection.clone(),
            owner,
            watches: Mutex::default(),
        })
    }

    pub(super) fn fired(&self, message: &Message) -> Option<PresenceEvent> {
        let header = message.header();
        if header.sender()?.as_str() != self.owner.as_str()
            || header.path()?.as_str() != MUTTER_IDLE_PATH
        {
            return None;
        }
        self.lock_watches()
            .fired(message.body().deserialize().ok()?)
    }

    pub(super) fn is_owner(&self, owner: &str) -> bool {
        self.owner.as_str() == owner
    }

    fn lock_watches(&self) -> MutexGuard<'_, WatchRegistry> {
        self.watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for MutterIdle {
    fn drop(&mut self) {
        self.lock_watches().release(self);
    }
}

impl IdleSource for MutterIdle {
    fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
        self.lock_watches().arm_idle(self, threshold_ms)
    }

    fn idle_time_ms(&self) -> Option<u64> {
        let reply = block_on(self.connection.call_method(
            Some(self.owner.as_str()),
            MUTTER_IDLE_PATH,
            Some(MUTTER_IDLE_IFACE),
            "GetIdletime",
            &(),
        ))
        .ok()?;
        reply.body().deserialize::<u64>().ok()
    }

    fn arm_user_active_watch(&self) -> Result<()> {
        self.lock_watches().arm_user_active(self)
    }
}
