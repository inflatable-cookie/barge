use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use futures_lite::future::block_on;
use futures_lite::StreamExt;
use zbus::wire::OwnedVariant;
use zbus::{Connection, MessageStream};

use super::watches::WatchRegistry;
use super::{
    MonotonicSystemClock, PresenceClock, PresenceEvent, PresenceMonitor, PresenceSource,
    SessionState,
};
use crate::power::clock_time;
use crate::{Error, Result};

mod gnome;
mod logind;

use gnome::{add_session_rules, MUTTER_IDLE_BUS, MUTTER_IDLE_IFACE, SESSION_MANAGER_IFACE};
use logind::{
    add_system_rules, query_logind_session, DBUS_PROPS_IFACE, LOGIND_MANAGER_IFACE,
    LOGIND_SESSION_IFACE,
};

struct LinuxPresenceSource {
    session_conn: Connection,
    system_conn: Connection,
    own_uid: u32,
    watches: Mutex<WatchRegistry>,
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
                    let (Some(iface), Some(member)) = (header.interface(), header.member()) else {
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
                            let _ = tx
                                .send(PresenceEvent::InhibitorChanged(source.is_idle_inhibited()));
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
