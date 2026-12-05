//! logind supplies the session, sleep notices, idle block inhibitors, and the
//! last-resort IdleHint when the session has no working display idle source.

use std::collections::HashMap;

use futures_lite::future::block_on;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, Message, MessageStream};

use super::super::{PresenceEvent, SessionState};
use super::bus::{self, PropertyChange, PROPERTIES};
use crate::power::clock_time;
use crate::Result;

const LOGIN: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";

pub(super) fn subscribe(conn: &Connection) -> Result<MessageStream> {
    bus::subscribe(
        conn,
        [
            bus::signal(LOGIN, MANAGER, "PrepareForSleep"),
            bus::signal(LOGIN, MANAGER, "SessionNew"),
            bus::signal(LOGIN, MANAGER, "SessionRemoved"),
            bus::signal(LOGIN, PROPERTIES, "PropertiesChanged"),
            bus::owner(LOGIN),
        ],
    )
}

pub(super) enum Event {
    Session,
    Inhibitors,
    OwnerChanged,
    Sleep(PresenceEvent),
}

pub(super) fn event(message: &Message) -> Option<Event> {
    let header = message.header();
    match bus::signal_name(&header)? {
        (MANAGER, "PrepareForSleep") => {
            let starting: bool = message.body().deserialize().ok()?;
            let monotonic = if starting {
                None
            } else {
                clock_time(libc::CLOCK_MONOTONIC)
            };
            Some(Event::Sleep(PresenceEvent::PrepareForSleep {
                starting,
                monotonic,
            }))
        }
        (MANAGER, "SessionNew" | "SessionRemoved") => Some(Event::Session),
        (PROPERTIES, "PropertiesChanged") => {
            property_event(&PropertyChange::from_message(message)?)
        }
        _ if bus::owner_changed(message).is_some_and(|(name, _)| name == LOGIN) => {
            Some(Event::OwnerChanged)
        }
        _ => None,
    }
}

fn property_event(change: &PropertyChange) -> Option<Event> {
    match change.interface.as_str() {
        SESSION
            if ["Active", "LockedHint", "IdleHint", "Type"]
                .iter()
                .any(|prop| change.includes(prop)) =>
        {
            Some(Event::Session)
        }
        MANAGER if change.includes("BlockInhibited") => Some(Event::Inhibitors),
        _ => None,
    }
}

type InhibitorRow = (String, String, String, String, u32, u32);

pub(super) fn idle_inhibited(conn: &Connection, uid: u32) -> Option<bool> {
    let reply =
        block_on(conn.call_method(Some(LOGIN), PATH, Some(MANAGER), "ListInhibitors", &())).ok()?;
    let list: Vec<InhibitorRow> = reply.body().deserialize().ok()?;
    Some(list.iter().any(|(what, _, _, mode, owner, _)| {
        *owner == uid && mode == "block" && what.split(':').any(|item| item == "idle")
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub state: SessionState,
    pub idle_hint: Option<bool>,
}

impl Snapshot {
    const UNKNOWN: Self = Self::session_only(SessionState::Unknown);

    const fn session_only(state: SessionState) -> Self {
        Self {
            state,
            idle_hint: None,
        }
    }
}

type Properties = HashMap<String, OwnedVariant>;

fn classify(props: &Properties, display_on_tty: bool) -> Snapshot {
    let kind = props
        .get("Type")
        .and_then(|value| <&str>::try_from(value).ok());
    let boolean = |key| props.get(key).and_then(|value| bool::try_from(value).ok());

    let graphical = matches!(kind, Some("x11" | "wayland"));
    if !(graphical || (display_on_tty && kind == Some("tty"))) {
        return if kind.is_some() {
            Snapshot::session_only(SessionState::Inactive)
        } else {
            Snapshot::UNKNOWN
        };
    }

    match (boolean("Active"), boolean("LockedHint")) {
        (Some(true), Some(false)) => Snapshot {
            state: SessionState::ActiveGraphical,
            // On a tty logind's IdleHint measures terminal activity.
            idle_hint: if graphical { boolean("IdleHint") } else { None },
        },
        (_, Some(true)) => Snapshot::session_only(SessionState::Locked),
        (Some(false), _) => Snapshot::session_only(SessionState::Inactive),
        _ => Snapshot::UNKNOWN,
    }
}

pub(super) fn snapshot(
    conn: &Connection,
    own_uid: u32,
    session_id: Option<&str>,
    display_session: bool,
) -> Snapshot {
    block_on(read_snapshot(conn, own_uid, session_id, display_session)).unwrap_or(Snapshot::UNKNOWN)
}

async fn read_snapshot(
    conn: &Connection,
    own_uid: u32,
    session_id: Option<&str>,
    display_session: bool,
) -> Option<Snapshot> {
    type SessionRow = (String, u32, String, String, OwnedObjectPath);
    let reply = conn
        .call_method(Some(LOGIN), PATH, Some(MANAGER), "ListSessions", &())
        .await
        .ok()?;
    let sessions: Vec<SessionRow> = reply.body().deserialize().ok()?;

    // A compositor launched inside a TTY login can use that session's
    // Active/LockedHint, provided the caller matches the explicit session ID.
    let display_on_tty = session_id.is_some() && display_session;
    let mut saw_locked = false;
    let mut saw_unknown = false;
    let mut found = false;
    for (id, uid, _, seat, path) in sessions {
        if seat.is_empty() || uid != own_uid || session_id.is_some_and(|selected| selected != id) {
            continue;
        }
        found = true;
        let props = conn
            .call_method(
                Some(LOGIN),
                path.as_str(),
                Some(PROPERTIES),
                "GetAll",
                &(SESSION,),
            )
            .await;
        let snap = props
            .ok()
            .and_then(|reply| reply.body().deserialize::<Properties>().ok())
            .map_or(Snapshot::UNKNOWN, |properties| {
                classify(&properties, display_on_tty)
            });
        match snap.state {
            SessionState::ActiveGraphical => return Some(snap),
            SessionState::Locked => saw_locked = true,
            SessionState::Unknown => saw_unknown = true,
            SessionState::Inactive => {}
        }
    }

    let state = if saw_locked {
        SessionState::Locked
    } else if saw_unknown || (session_id.is_some() && !found) {
        SessionState::Unknown
    } else {
        SessionState::Inactive
    };
    Some(Snapshot::session_only(state))
}

#[cfg(test)]
mod tests {
    use zbus::wire::Variant;

    use super::*;

    #[test]
    fn hint_belongs_to_the_active_unlocked_graphical_session() {
        let mut props: Properties = [
            (
                "Type".into(),
                OwnedVariant::try_from(Variant::from("wayland")).unwrap(),
            ),
            (
                "Active".into(),
                OwnedVariant::try_from(Variant::from(true)).unwrap(),
            ),
            (
                "LockedHint".into(),
                OwnedVariant::try_from(Variant::from(false)).unwrap(),
            ),
        ]
        .into();
        assert_eq!(
            classify(&props, false),
            Snapshot {
                state: SessionState::ActiveGraphical,
                idle_hint: None
            }
        );
        for idle in [true, false] {
            props.insert(
                "IdleHint".into(),
                OwnedVariant::try_from(Variant::from(idle)).unwrap(),
            );
            assert_eq!(
                classify(&props, false),
                Snapshot {
                    state: SessionState::ActiveGraphical,
                    idle_hint: Some(idle)
                }
            );
        }
        props.insert(
            "LockedHint".into(),
            OwnedVariant::try_from(Variant::from(true)).unwrap(),
        );
        assert_eq!(
            classify(&props, false),
            Snapshot::session_only(SessionState::Locked)
        );
    }

    #[test]
    fn a_live_display_in_an_explicit_tty_session_uses_seat_state_only() {
        let props: Properties = [
            (
                "Type".into(),
                OwnedVariant::try_from(Variant::from("tty")).unwrap(),
            ),
            (
                "Active".into(),
                OwnedVariant::try_from(Variant::from(true)).unwrap(),
            ),
            (
                "LockedHint".into(),
                OwnedVariant::try_from(Variant::from(false)).unwrap(),
            ),
            (
                "IdleHint".into(),
                OwnedVariant::try_from(Variant::from(true)).unwrap(),
            ),
        ]
        .into();
        assert_eq!(
            classify(&props, true),
            Snapshot::session_only(SessionState::ActiveGraphical)
        );
        assert_eq!(
            classify(&props, false),
            Snapshot::session_only(SessionState::Inactive)
        );
    }

    #[test]
    fn changed_and_invalidated_idle_hints_trigger_a_session_read() {
        for (changed, invalidated) in [
            (HashMap::from([("IdleHint", Variant::from(true))]), vec![]),
            (HashMap::new(), vec!["IdleHint"]),
        ] {
            let message = Message::signal(
                "/org/freedesktop/login1/session/_1",
                PROPERTIES,
                "PropertiesChanged",
            )
            .build(&(SESSION, changed, invalidated))
            .unwrap();
            assert!(matches!(event(&message), Some(Event::Session)));
        }
    }
}
