//! Select one desktop idle source and consume its events alongside logind
//! session/sleep signals and all available inhibitor providers.

mod bus;
mod gnome;
mod inhibitors;
mod logind;
mod policy;
mod selection;
mod wayland;
mod x11;

pub(super) use policy::GsettingsIdlePolicy;

use std::future::pending;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use async_io::{Async, Timer};
use futures_lite::future::{block_on, or};
use futures_lite::StreamExt;
use zbus::{Connection, Message, MessageStream};

use super::{
    remove_presence_file, DesktopPolicyCache, IdleSource, MonotonicSystemClock, PresenceEvent,
    PresenceMonitor, SessionState,
};
use crate::{Error, Result};
use gnome::MutterIdle;
use inhibitors::Inhibitors;
use selection::{select, IdleKind, Probes, SessionEnvironment};
use wayland::WaylandEvents;
use x11::X11Events;

const BUS_CALL_TIMEOUT: Duration = Duration::from_secs(2);
const INHIBITOR_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

enum Idle {
    Mutter(Arc<MutterIdle>),
    Wayland(WaylandEvents),
    X11(X11Events),
    Logind,
}

impl Idle {
    fn connect(kind: IdleKind, session: Option<&Connection>) -> Result<Option<Self>> {
        match kind {
            IdleKind::Mutter => Ok(session
                .and_then(MutterIdle::connect)
                .map(|idle| Self::Mutter(Arc::new(idle)))),
            IdleKind::Wayland => WaylandEvents::connect().map(|idle| idle.map(Self::Wayland)),
            IdleKind::X11 => X11Events::connect().map(|idle| idle.map(Self::X11)),
            IdleKind::Logind => Ok(Some(Self::Logind)),
        }
    }

    fn kind(&self) -> IdleKind {
        match self {
            Self::Mutter(_) => IdleKind::Mutter,
            Self::Wayland(_) => IdleKind::Wayland,
            Self::X11(_) => IdleKind::X11,
            Self::Logind => IdleKind::Logind,
        }
    }

    fn source(&self) -> Option<Arc<dyn IdleSource>> {
        match self {
            Self::Mutter(idle) => Some(idle.clone()),
            Self::Wayland(events) => Some(events.idle.clone()),
            Self::X11(events) => Some(events.idle.clone()),
            Self::Logind => None,
        }
    }

    async fn next(&mut self) -> Result<PresenceEvent> {
        match self {
            Self::Wayland(events) => events.next_event().await,
            Self::X11(events) => events.next_event().await,
            Self::Mutter(_) | Self::Logind => pending().await,
        }
    }
}

struct Session {
    env: SessionEnvironment,
    session_id: Option<String>,
    probes: Probes,
    idle: Idle,
    inhibitors: Arc<Inhibitors>,
    system: MessageStream,
    desktop: Option<MessageStream>,
}

impl Session {
    fn select_idle(&mut self, monitor: &mut PresenceMonitor) -> Result<()> {
        loop {
            let kind = select(&self.env, self.probes);
            let conn = self
                .inhibitors
                .session
                .as_ref()
                .filter(|_| self.desktop.is_some());
            match Idle::connect(kind, conn) {
                Ok(Some(idle)) => {
                    monitor.replace_idle_source(idle.source())?;
                    if kind == IdleKind::Logind || monitor.idle_monitor_available {
                        self.idle = idle;
                        return Ok(());
                    }
                    eprintln!(
                        "barged presence: {} could not arm its watches or read its counter",
                        kind.label()
                    );
                }
                Ok(None) => {}
                Err(error) => eprintln!("barged presence: {error}"),
            }
            self.probes.disable(kind);
        }
    }

    fn refresh_session(&self, monitor: &mut PresenceMonitor) -> Result<()> {
        let snapshot = logind::snapshot(
            &self.inhibitors.system,
            self.inhibitors.own_uid,
            self.session_id.as_deref(),
            self.env.wayland_display || self.env.x_display,
        );
        if monitor.session != SessionState::ActiveGraphical
            && snapshot.state == SessionState::ActiveGraphical
        {
            self.inhibitors.refresh(self.desktop.is_some());
        }
        monitor.update_logind(snapshot.state, snapshot.idle_hint)
    }

    fn refresh_inhibitors(&self, monitor: &mut PresenceMonitor) -> Result<()> {
        let inhibited = self.inhibitors.refresh(self.desktop.is_some());
        monitor.handle_event(PresenceEvent::InhibitorChanged(inhibited))
    }

    fn lose_idle(&mut self, monitor: &mut PresenceMonitor, reason: &str) -> Result<()> {
        self.probes.disable(self.idle.kind());
        self.reselect_idle(monitor, reason)
    }

    fn reselect_idle(&mut self, monitor: &mut PresenceMonitor, reason: &str) -> Result<()> {
        eprintln!(
            "barged presence: {} lost ({reason})",
            self.idle.kind().label()
        );
        monitor.handle_event(PresenceEvent::IdleMonitorAvailable(false))?;
        self.idle = Idle::Logind;
        // Clear the hint while selecting. The new display watch or a fresh
        // logind snapshot will establish presence after the switch.
        monitor.logind_idle_hint = None;
        self.select_idle(monitor)?;
        self.refresh_session(monitor)?;
        eprintln!(
            "barged presence: idle source is now {}",
            self.idle.kind().label()
        );
        Ok(())
    }

    fn desktop_event(&mut self, monitor: &mut PresenceMonitor, message: &Message) -> Result<()> {
        let header = message.header();
        match bus::signal_name(&header) {
            Some((gnome::MUTTER_IDLE_IFACE, "WatchFired")) => {
                if let Idle::Mutter(idle) = &self.idle {
                    if let Some(event) = idle.fired(message) {
                        monitor.handle_event(event)?;
                    }
                }
            }
            Some(
                (gnome::SESSION_MANAGER, "InhibitorAdded" | "InhibitorRemoved")
                | (inhibitors::POWERDEVIL, "InhibitionsChanged"),
            ) => self.refresh_inhibitors(monitor)?,
            _ => {
                if let Some((name, owner)) = bus::owner_changed(message) {
                    match name.as_str() {
                        gnome::MUTTER_IDLE_BUS => self.mutter_owner_changed(monitor, &owner)?,
                        gnome::SESSION_MANAGER | inhibitors::POWERDEVIL => {
                            self.refresh_inhibitors(monitor)?
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn mutter_owner_changed(&mut self, monitor: &mut PresenceMonitor, owner: &str) -> Result<()> {
        if let Idle::Mutter(idle) = &self.idle {
            if idle.is_owner(owner) {
                return Ok(());
            }
            self.probes.mutter = !owner.is_empty();
            return self.reselect_idle(monitor, "D-Bus name owner changed");
        }
        if !owner.is_empty() {
            self.probes.mutter = true;
            if select(&self.env, self.probes) == IdleKind::Mutter {
                self.select_idle(monitor)?;
                self.refresh_session(monitor)?;
                eprintln!(
                    "barged presence: idle source is now {}",
                    self.idle.kind().label()
                );
            }
        }
        Ok(())
    }

    fn system_event(&self, monitor: &mut PresenceMonitor, message: &Message) -> Result<()> {
        match logind::event(message) {
            Some(logind::Event::Session) => self.refresh_session(monitor)?,
            Some(logind::Event::Inhibitors) => self.refresh_inhibitors(monitor)?,
            Some(logind::Event::OwnerChanged) => {
                self.refresh_session(monitor)?;
                self.refresh_inhibitors(monitor)?;
            }
            Some(logind::Event::Sleep(event)) => {
                if self.idle.kind() == IdleKind::Logind
                    && matches!(
                        event,
                        PresenceEvent::PrepareForSleep {
                            starting: false,
                            ..
                        }
                    )
                {
                    self.refresh_session(monitor)?;
                }
                monitor.handle_event(event)?;
            }
            None => {}
        }
        Ok(())
    }

    fn run_loop(
        &mut self,
        monitor: &mut PresenceMonitor,
        stop: &Async<UnixStream>,
        policy_rx: &mut tokio::sync::mpsc::Receiver<()>,
    ) -> Result<()> {
        let mut next_refresh = Instant::now() + INHIBITOR_REFRESH_INTERVAL;
        loop {
            let wake =
                block_on(or(
                    async { Wake::Stop(stop.readable().await) },
                    or(
                        async { Wake::System(self.system.next().await) },
                        or(
                            async { Wake::Desktop(next_desktop(&mut self.desktop).await) },
                            or(
                                async {
                                    next_policy_change(policy_rx).await;
                                    Wake::Policy
                                },
                                or(async { Wake::Idle(self.idle.next().await) }, async {
                                    Timer::after(monitor.next_wait().0.min(
                                        next_refresh.saturating_duration_since(Instant::now()),
                                    ))
                                    .await;
                                    Wake::Heartbeat
                                }),
                            ),
                        ),
                    ),
                ));
            match wake {
                Wake::Stop(result) => {
                    result.map_err(|e| Error::new(format!("presence stop signal failed: {e}")))?;
                    return Ok(());
                }
                Wake::System(Some(Ok(message))) => self.system_event(monitor, &message)?,
                Wake::System(_) => {
                    return Err(Error::new("presence lost its system D-Bus connection"))
                }
                Wake::Desktop(Some(Ok(message))) => self.desktop_event(monitor, &message)?,
                Wake::Desktop(_) => {
                    self.desktop = None;
                    if self.idle.kind() == IdleKind::Mutter {
                        self.lose_idle(monitor, "session D-Bus disconnected")?;
                    }
                    self.refresh_inhibitors(monitor)?;
                }
                Wake::Idle(Ok(event)) => monitor.handle_event(event)?,
                Wake::Idle(Err(error)) => self.lose_idle(monitor, &error.to_string())?,
                Wake::Policy => monitor.handle_event(PresenceEvent::PolicyChanged)?,
                Wake::Heartbeat => {}
            }
            monitor.finish_confirmation();
            monitor.sync_file()?;
            if Instant::now() >= next_refresh {
                monitor.handle_event(PresenceEvent::Refresh)?;
                next_refresh = Instant::now() + INHIBITOR_REFRESH_INTERVAL;
            }
            if self.idle.kind() != IdleKind::Logind && !monitor.idle_monitor_available {
                self.lose_idle(monitor, "watch or counter failed")?;
            }
            monitor.tick_heartbeat()?;
        }
    }
}

enum Wake {
    Stop(std::io::Result<()>),
    System(Option<zbus::Result<Message>>),
    Desktop(Option<zbus::Result<Message>>),
    Idle(Result<PresenceEvent>),
    Policy,
    Heartbeat,
}

async fn next_desktop(stream: &mut Option<MessageStream>) -> Option<zbus::Result<Message>> {
    match stream {
        Some(stream) => stream.next().await,
        None => pending().await,
    }
}

fn subscribe_desktop(conn: &Connection) -> Result<MessageStream> {
    bus::subscribe(
        conn,
        [
            bus::signal(
                gnome::MUTTER_IDLE_BUS,
                gnome::MUTTER_IDLE_IFACE,
                "WatchFired",
            ),
            bus::owner(gnome::MUTTER_IDLE_BUS),
            bus::signal(
                gnome::SESSION_MANAGER,
                gnome::SESSION_MANAGER,
                "InhibitorAdded",
            ),
            bus::signal(
                gnome::SESSION_MANAGER,
                gnome::SESSION_MANAGER,
                "InhibitorRemoved",
            ),
            bus::owner(gnome::SESSION_MANAGER),
            bus::signal(
                inhibitors::POWERDEVIL,
                inhibitors::POWERDEVIL,
                "InhibitionsChanged",
            ),
            bus::owner(inhibitors::POWERDEVIL),
        ],
    )
}

/// Wake the presence loop when the background policy reader sees a new value.
/// `None` from the channel means the reader is gone; the branch then waits
/// forever so the helper keeps publishing the last cached policy.
async fn next_policy_change(rx: &mut tokio::sync::mpsc::Receiver<()>) {
    match rx.recv().await {
        Some(()) => {}
        // The reader is gone; keep publishing the last cached policy.
        None => std::future::pending().await,
    }
}

fn stop_signal(stop_rx: mpsc::Receiver<()>) -> Result<Async<UnixStream>> {
    let (reader, writer) = UnixStream::pair()
        .map_err(|e| Error::new(format!("cannot create presence stop signal: {e}")))?;
    let reader = Async::new(reader)
        .map_err(|e| Error::new(format!("cannot watch presence stop signal: {e}")))?;
    thread::Builder::new()
        .name("barged-presence-stop".into())
        .spawn(move || {
            let _ = stop_rx.recv();
            drop(writer);
        })
        .map_err(|e| Error::new(format!("cannot start presence stop watcher: {e}")))?;
    Ok(reader)
}

pub(super) fn run(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
    // Remove any file left by an interrupted helper before probing sources.
    remove_presence_file(output)?;
    // SAFETY: geteuid has no preconditions and returns this process's effective UID.
    let own_uid = unsafe { libc::geteuid() };
    let system_conn = block_on(
        zbus::connection::Builder::system()
            .method_timeout(BUS_CALL_TIMEOUT)
            .build(),
    )
    .map_err(|e| Error::new(format!("cannot reach the system D-Bus: {e}")))?;
    let system = logind::subscribe(&system_conn)?;

    // The session bus is optional. Some Wayland sessions only have display and
    // logind support. Mutter uses the same connection for calls and signals.
    let session_conn = block_on(
        zbus::connection::Builder::session()
            .method_timeout(BUS_CALL_TIMEOUT)
            .build(),
    )
    .ok();
    let desktop = session_conn.as_ref().map(subscribe_desktop).transpose()?;
    let inhibitors = Arc::new(Inhibitors::new(
        system_conn,
        own_uid,
        session_conn,
        crate::config::fallback_state_dir(),
    ));
    inhibitors.refresh(desktop.is_some());
    let mut session = Session {
        env: SessionEnvironment::read(),
        session_id: std::env::var("XDG_SESSION_ID")
            .ok()
            .filter(|id| !id.is_empty()),
        probes: Probes {
            mutter: desktop.is_some(),
            ..Probes::ALL
        },
        idle: Idle::Logind,
        inhibitors: inhibitors.clone(),
        system,
        desktop,
    };

    let stop = stop_signal(stop_rx)?;
    // The desktop's settings are read off the event loop, so returning from
    // idle publishes at once even when `gsettings` is slow.
    let policy_cache = DesktopPolicyCache::default();
    let policy_stop = Arc::new(AtomicBool::new(false));
    let (policy_tx, mut policy_rx) = tokio::sync::mpsc::channel(1);
    policy::watch(
        Arc::new(GsettingsIdlePolicy),
        policy_cache.clone(),
        Arc::clone(&policy_stop),
        Arc::new(move || {
            // A pending wake is enough; a full channel already has one.
            let _ = policy_tx.try_send(());
        }),
    );
    let mut monitor = PresenceMonitor::new(
        output,
        None,
        inhibitors,
        Arc::new(MonotonicSystemClock::default()),
    )
    .with_desktop_policy(policy_cache);
    monitor.init(SessionState::Unknown)?;
    let result = (|| {
        session.select_idle(&mut monitor)?;
        session.refresh_session(&mut monitor)?;
        if session.idle.kind() != IdleKind::Logind && !monitor.idle_monitor_available {
            session.lose_idle(&mut monitor, "initial idle counter read failed")?;
        }
        let available = session.inhibitors.available();
        let inhibitors = if available.is_empty() {
            "none".to_owned()
        } else {
            available.join(", ")
        };
        eprintln!(
            "barged presence: idle source {}; inhibitor sources {inhibitors}",
            session.idle.kind().label()
        );
        session.run_loop(&mut monitor, &stop, &mut policy_rx)
    })();
    policy_stop.store(true, Ordering::SeqCst);
    let cleanup = monitor.cleanup();
    result.and(cleanup)
}
