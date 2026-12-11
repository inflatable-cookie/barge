//! logind supplies the session, sleep notices, idle block inhibitors, and the
//! last-resort IdleHint when the session has no working display idle source.

use std::collections::HashMap;

use futures_lite::future::block_on;
use zbus::wire::{OwnedObjectPath, OwnedVariant};
use zbus::{Connection, Message, MessageStream};

use super::super::{PresenceEvent, SessionState};
use super::bus::{self, PropertyChange, PROPERTIES};
use crate::daemon_identity::DaemonIdentity;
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

/// Whether a process other than barged's own daemon holds an idle block
/// inhibitor owned by `uid`. `daemon` is the recorded daemon, if any.
pub(super) fn idle_inhibited(
    conn: &Connection,
    uid: u32,
    daemon: Option<DaemonIdentity>,
) -> Option<bool> {
    let reply =
        block_on(conn.call_method(Some(LOGIN), PATH, Some(MANAGER), "ListInhibitors", &())).ok()?;
    let list: Vec<InhibitorRow> = reply.body().deserialize().ok()?;
    Some(foreign_idle_block(&list, uid, daemon))
}

/// Whether `rows` hold an idle block inhibitor owned by `uid` that is not the
/// daemon's own. Own locks are matched by the holder's PID and start time;
/// the `who` string is not trusted, since any process can name itself `barged`.
/// Without a recorded daemon nothing is excluded.
fn foreign_idle_block(rows: &[InhibitorRow], uid: u32, daemon: Option<DaemonIdentity>) -> bool {
    rows.iter().any(|(what, _who, _why, mode, owner, pid)| {
        *owner == uid
            && mode == "block"
            && what.split(':').any(|item| item == "idle")
            && !daemon.is_some_and(|daemon| daemon.is_process(*pid))
    })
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

    fn row(who: &str, what: &str, mode: &str, owner: u32, pid: u32) -> InhibitorRow {
        (
            what.to_string(),
            who.to_string(),
            "why".to_string(),
            mode.to_string(),
            owner,
            pid,
        )
    }

    /// The test process as the recorded daemon.
    fn this_process_as_daemon() -> DaemonIdentity {
        let pid = std::process::id();
        DaemonIdentity {
            pid,
            start_ticks: crate::daemon_identity::process_start_ticks(pid).unwrap(),
        }
    }

    #[test]
    fn barged_own_keep_awake_lock_alone_is_not_activity() {
        let daemon = this_process_as_daemon();
        let rows = [row("barged", "sleep:idle", "block", 1000, daemon.pid)];
        assert!(!foreign_idle_block(&rows, 1000, Some(daemon)));
    }

    #[test]
    fn a_foreign_idle_block_from_the_same_user_is_activity() {
        let daemon = this_process_as_daemon();
        let rows = [
            row("barged", "sleep:idle", "block", 1000, daemon.pid),
            row("Steam", "idle", "block", 1000, daemon.pid + 1),
        ];
        assert!(foreign_idle_block(&rows, 1000, Some(daemon)));
    }

    #[test]
    fn a_process_named_barged_is_not_the_daemon() {
        let daemon = this_process_as_daemon();
        let rows = [row("barged", "idle", "block", 1000, daemon.pid + 1)];
        assert!(foreign_idle_block(&rows, 1000, Some(daemon)));
    }

    #[test]
    fn a_reused_daemon_pid_does_not_hide_a_new_process() {
        let daemon = this_process_as_daemon();
        let stale = DaemonIdentity {
            start_ticks: daemon.start_ticks + 1,
            ..daemon
        };
        let rows = [row("mpv", "idle", "block", 1000, daemon.pid)];
        assert!(foreign_idle_block(&rows, 1000, Some(stale)));
    }

    #[test]
    fn without_a_recorded_daemon_every_same_user_idle_block_counts() {
        let daemon = this_process_as_daemon();
        let rows = [row("barged", "sleep:idle", "block", 1000, daemon.pid)];
        assert!(foreign_idle_block(&rows, 1000, None));
    }

    #[test]
    fn the_managed_account_keeps_its_own_locks_out_of_the_user_reading() {
        let daemon = this_process_as_daemon();
        // Managed barged holds its lock under its service account, not the
        // desk user, so the desk user's reading never sees it.
        let rows = [row("barged", "sleep:idle", "block", 987, daemon.pid)];
        assert!(!foreign_idle_block(&rows, 1000, None));
        assert!(!foreign_idle_block(&rows, 1000, Some(daemon)));
        // A different user's foreign idle block is still not the desk user's.
        let other = [row("Steam", "idle", "block", 987, 4242)];
        assert!(!foreign_idle_block(&other, 1000, Some(daemon)));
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
