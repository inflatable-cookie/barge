use std::collections::HashMap;

use futures_lite::future::block_on;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, MatchRule};

use super::super::SessionState;
use super::LinuxPresenceSource;
use crate::{Error, Result};

const LOGIND_BUS: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
pub(super) const LOGIND_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
pub(super) const LOGIND_SESSION_IFACE: &str = "org.freedesktop.login1.Session";
pub(super) const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";

impl LinuxPresenceSource {
    pub(super) fn logind_idle_inhibited(&self) -> bool {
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

pub(super) fn add_system_rules(conn: &Connection) -> Result<()> {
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

pub(super) fn query_logind_session(connection: &Connection, own_uid: u32) -> SessionState {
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
