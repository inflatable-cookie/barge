//! `barged presence` D-Bus integration tests against private `dbus-daemon`
//! instances.
//!
//! Linux only. Starts private session and system buses with fake
//! `org.gnome.Mutter.IdleMonitor`, `org.gnome.SessionManager`, and
//! `org.freedesktop.login1` services. Mutter `WatchFired` signals are emitted
//! strictly addressed (`destination = Some(caller)`) to prove watch registration
//! and signal reception share one session bus connection.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use barge::testing::TempDir;
use barged::presence::{SOURCE_IDLE_MONITOR, SOURCE_INHIBITOR, SOURCE_LOGIND};
use barged::{PresenceDocument, PresenceState};
use zbus::names::OwnedUniqueName;
use zbus::wire::{OwnedObjectPath, Variant};

const SESSION_PATH: &str = "/org/freedesktop/login1/session/_31";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_SESSION: &str = "org.freedesktop.login1.Session";
const MUTTER_PATH: &str = "/org/gnome/Mutter/IdleMonitor/Core";
const MUTTER_IFACE: &str = "org.gnome.Mutter.IdleMonitor";
const POWERDEVIL: &str = "org.kde.Solid.PowerManagement.PolicyAgent";
const POWERDEVIL_PATH: &str = "/org/kde/Solid/PowerManagement/PolicyAgent";

struct PrivateBus {
    child: Child,
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const BUS_CONFIG: &str = r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#;

fn start_private_bus(dir: &TempDir, name: &str) -> Option<(PrivateBus, String)> {
    let config = dir.path().join(format!("{name}.conf"));
    let base = dir
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .expect("temp dir has UTF-8 name");
    let address = format!("unix:abstract={base}-{name}");
    fs::write(
        &config,
        BUS_CONFIG.replace(
            "<auth>EXTERNAL</auth>",
            &format!("<listen>{address}</listen>\n  <auth>EXTERNAL</auth>"),
        ),
    )
    .expect("bus config written");
    let mut child = Command::new("dbus-daemon")
        .arg("--config-file")
        .arg(&config)
        .arg("--nofork")
        .arg("--print-address=1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut first = String::new();
    BufReader::new(stdout)
        .read_line(&mut first)
        .expect("dbus-daemon prints address");
    let printed = first.trim().to_string();
    if !printed.starts_with("unix:") {
        let _ = child.kill();
        let _ = child.wait();
        let mut stderr = String::new();
        let _ = child
            .stderr
            .take()
            .expect("stderr piped")
            .read_to_string(&mut stderr);
        panic!("unexpected dbus-daemon address {printed:?}: {stderr}");
    }
    Some((PrivateBus { child }, printed))
}

#[derive(Default)]
struct FakeMutterState {
    idle_ms: AtomicU64,
    fail_idle_watch: AtomicBool,
    next_id: AtomicU32,
    idle_watch: Mutex<Option<(OwnedUniqueName, u32)>>,
    active_watch: Mutex<Option<(OwnedUniqueName, u32)>>,
}

#[derive(Clone)]
struct FakeMutter {
    state: Arc<FakeMutterState>,
}

#[zbus::interface(name = "org.gnome.Mutter.IdleMonitor")]
impl FakeMutter {
    fn get_idletime(&self) -> u64 {
        self.state.idle_ms.load(Ordering::SeqCst)
    }

    fn add_idle_watch(
        &self,
        _interval: u64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<u32> {
        if self.state.fail_idle_watch.load(Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed(
                "AddIdleWatch disabled for test".to_string(),
            ));
        }
        let sender = header
            .sender()
            .expect("D-Bus call has unique sender")
            .to_owned();
        let id = self.state.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        *self.state.idle_watch.lock().unwrap() = Some((sender.into(), id));
        Ok(id)
    }

    fn add_user_active_watch(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<u32> {
        let sender = header
            .sender()
            .expect("D-Bus call has unique sender")
            .to_owned();
        let id = self.state.next_id.fetch_add(1, Ordering::SeqCst) + 100;
        *self.state.active_watch.lock().unwrap() = Some((sender.into(), id));
        Ok(id)
    }
}

struct FakeSessionManager;

#[zbus::interface(name = "org.gnome.SessionManager")]
impl FakeSessionManager {
    fn is_inhibited(&self, _flags: u32) -> bool {
        false
    }
}

struct FakePowerDevil(Arc<AtomicBool>);

#[zbus::interface(name = "org.kde.Solid.PowerManagement.PolicyAgent")]
impl FakePowerDevil {
    fn has_inhibition(&self, flags: u32) -> bool {
        assert_eq!(flags, 4, "PowerDevil screen-idle policy");
        self.0.load(Ordering::SeqCst)
    }
}

struct FakeLogindManager {
    uid: u32,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeLogindManager {
    fn list_sessions(&self) -> Vec<(String, u32, String, String, OwnedObjectPath)> {
        vec![(
            "1".to_string(),
            self.uid,
            "user".to_string(),
            "seat0".to_string(),
            OwnedObjectPath::try_from(SESSION_PATH).unwrap(),
        )]
    }

    fn list_inhibitors(&self) -> Vec<(String, String, String, String, u32, u32)> {
        Vec::new()
    }
}

struct FakeLogindSession {
    locked: Arc<AtomicBool>,
    idle: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl FakeLogindSession {
    #[zbus(property)]
    fn r#type(&self) -> &str {
        "wayland"
    }

    #[zbus(property)]
    fn active(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }
    #[zbus(property)]
    fn idle_hint(&self) -> bool {
        self.idle.load(Ordering::SeqCst)
    }
}

fn emit_logind_bool(conn: &zbus::Connection, name: &str, value: bool) {
    let changed = HashMap::from([(name, Variant::from(value))]);
    futures_lite::future::block_on(conn.emit_signal(
        None::<&str>,
        SESSION_PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(LOGIND_SESSION, changed, Vec::<&str>::new()),
    ))
    .unwrap();
}

fn wait_for_doc(
    path: &Path,
    predicate: impl Fn(&PresenceDocument) -> bool,
    context: &str,
) -> PresenceDocument {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(bytes) = fs::read(path) {
            if let Ok(doc) = serde_json::from_slice::<PresenceDocument>(&bytes) {
                if predicate(&doc) {
                    return doc;
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    let last = fs::read_to_string(path).unwrap_or_else(|e| format!("<missing: {e}>"));
    panic!("timed out waiting for {context}; last file contents: {last}");
}

#[test]
fn presence_follows_addressed_watches_inhibitors_and_logind_fallback() {
    let dir = TempDir::new("barged-presence-bus").unwrap();
    let Some((_session_bus, session_addr)) = start_private_bus(&dir, "session") else {
        eprintln!("skipped: dbus-daemon is not installed");
        return;
    };
    let Some((_system_bus, system_addr)) = start_private_bus(&dir, "system") else {
        eprintln!("skipped: dbus-daemon is not installed");
        return;
    };

    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &session_addr);
    std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", &system_addr);
    for name in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_ID",
        "XDG_CURRENT_DESKTOP",
    ] {
        std::env::remove_var(name);
    }

    // SAFETY: geteuid has no preconditions.
    let own_uid = unsafe { libc::geteuid() };

    let mutter_state = Arc::new(FakeMutterState::default());
    mutter_state.idle_ms.store(1_000, Ordering::SeqCst);

    let (session_srv, system_srv, locked, idle_hint, kde_inhibited) =
        futures_lite::future::block_on(async {
            let session_srv = zbus::Connection::session().await.unwrap();
            session_srv
                .request_name("org.gnome.Mutter.IdleMonitor")
                .await
                .unwrap();
            session_srv
                .object_server()
                .at(
                    MUTTER_PATH,
                    FakeMutter {
                        state: Arc::clone(&mutter_state),
                    },
                )
                .await
                .unwrap();
            session_srv
                .request_name("org.gnome.SessionManager")
                .await
                .unwrap();
            session_srv
                .object_server()
                .at("/org/gnome/SessionManager", FakeSessionManager)
                .await
                .unwrap();

            let kde_inhibited = Arc::new(AtomicBool::new(false));
            session_srv.request_name(POWERDEVIL).await.unwrap();
            session_srv
                .object_server()
                .at(POWERDEVIL_PATH, FakePowerDevil(kde_inhibited.clone()))
                .await
                .unwrap();

            let locked = Arc::new(AtomicBool::new(false));
            let idle_hint = Arc::new(AtomicBool::new(true));
            let system_srv = zbus::Connection::system().await.unwrap();
            system_srv
                .request_name("org.freedesktop.login1")
                .await
                .unwrap();
            system_srv
                .object_server()
                .at(LOGIND_PATH, FakeLogindManager { uid: own_uid })
                .await
                .unwrap();
            system_srv
                .object_server()
                .at(
                    SESSION_PATH,
                    FakeLogindSession {
                        locked: Arc::clone(&locked),
                        idle: Arc::clone(&idle_hint),
                    },
                )
                .await
                .unwrap();
            (session_srv, system_srv, locked, idle_hint, kde_inhibited)
        });

    // Part 1: addressed WatchFired signals arrive on the same connection that
    // registered AddIdleWatch and AddUserActiveWatch.
    let out = dir.child("user.json");
    let (stop_tx, stop_rx) = mpsc::channel();
    let out_thread = out.clone();
    let handle = thread::spawn(move || barged::run_presence_helper(&out_thread, stop_rx));

    let initial = wait_for_doc(
        &out,
        |d| d.state == PresenceState::Active && d.source == SOURCE_IDLE_MONITOR,
        "initial active presence",
    );
    assert_eq!(initial.state, PresenceState::Active);

    let (idle_dest, idle_id) = mutter_state
        .idle_watch
        .lock()
        .unwrap()
        .clone()
        .expect("AddIdleWatch was registered");
    mutter_state.idle_ms.store(300_000, Ordering::SeqCst);
    futures_lite::future::block_on(session_srv.emit_signal(
        Some(idle_dest.as_str()),
        MUTTER_PATH,
        MUTTER_IFACE,
        "WatchFired",
        &idle_id,
    ))
    .unwrap();

    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Idle && d.source == SOURCE_IDLE_MONITOR,
        "idle transition from addressed WatchFired",
    );

    kde_inhibited.store(true, Ordering::SeqCst);
    futures_lite::future::block_on(session_srv.emit_signal(
        None::<&str>,
        POWERDEVIL_PATH,
        POWERDEVIL,
        "InhibitionsChanged",
        &(),
    ))
    .unwrap();
    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Active && d.source == SOURCE_INHIBITOR,
        "PowerDevil keeps the idle session active",
    );
    futures_lite::future::block_on(session_srv.release_name(POWERDEVIL)).unwrap();
    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Idle && d.source == SOURCE_IDLE_MONITOR,
        "PowerDevil disappearing clears its inhibition",
    );

    // Wait briefly for arm_user_active_watch() to complete.
    let active_deadline = Instant::now() + Duration::from_secs(3);
    let (active_dest, active_id) = loop {
        if let Some(pair) = mutter_state.active_watch.lock().unwrap().clone() {
            break pair;
        }
        assert!(
            Instant::now() < active_deadline,
            "timed out waiting for AddUserActiveWatch registration"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        active_dest.as_str(),
        idle_dest.as_str(),
        "AddUserActiveWatch and AddIdleWatch must share one bus sender"
    );

    mutter_state.idle_ms.store(50, Ordering::SeqCst);
    futures_lite::future::block_on(session_srv.emit_signal(
        Some(active_dest.as_str()),
        MUTTER_PATH,
        MUTTER_IFACE,
        "WatchFired",
        &active_id,
    ))
    .unwrap();

    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Active && d.source == SOURCE_IDLE_MONITOR,
        "active transition from addressed WatchFired",
    );

    // Losing Mutter at runtime invalidates its last reading. Logind supplies
    // both the first fallback reading and later changes to the hint.
    futures_lite::future::block_on(session_srv.release_name(MUTTER_IFACE)).unwrap();
    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Idle && d.source == SOURCE_LOGIND,
        "Mutter runtime fallback",
    );
    idle_hint.store(false, Ordering::SeqCst);
    emit_logind_bool(&system_srv, "IdleHint", false);
    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Active && d.source == SOURCE_LOGIND,
        "logind hint reset",
    );

    mutter_state.idle_ms.store(300_000, Ordering::SeqCst);
    futures_lite::future::block_on(session_srv.request_name(MUTTER_IFACE)).unwrap();
    wait_for_doc(
        &out,
        |d| d.state == PresenceState::Idle && d.source == SOURCE_IDLE_MONITOR,
        "Mutter returns",
    );

    stop_tx.send(()).unwrap();
    handle.join().unwrap().unwrap();
    assert!(!out.exists(), "clean shutdown removes presence file");

    // Part 2: if GetIdletime succeeds but AddIdleWatch fails, the helper falls
    // back to logind instead of reporting active without a transition watch.
    mutter_state.fail_idle_watch.store(true, Ordering::SeqCst);
    let out2 = dir.child("fallback.json");
    let (stop_tx2, stop_rx2) = mpsc::channel();
    let out2_thread = out2.clone();
    let handle2 = thread::spawn(move || barged::run_presence_helper(&out2_thread, stop_rx2));

    wait_for_doc(
        &out2,
        |d| d.state == PresenceState::Active && d.source == SOURCE_LOGIND,
        "startup fallback when AddIdleWatch fails",
    );

    locked.store(true, Ordering::SeqCst);
    emit_logind_bool(&system_srv, "LockedHint", true);

    let locked_doc = wait_for_doc(
        &out2,
        |d| d.state == PresenceState::Locked && d.source == SOURCE_LOGIND,
        "locked fallback from logind PropertiesChanged",
    );
    assert_eq!(locked_doc.state, PresenceState::Locked);

    stop_tx2.send(()).unwrap();
    handle2.join().unwrap().unwrap();
}
