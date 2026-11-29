//! logind's notices and the daemon's barrier, against a real D-Bus.
//!
//! Linux only. The test starts a private `dbus-daemon`, points the system bus
//! address at it, and serves a fake `org.freedesktop.login1` on it. The fake's
//! power methods answer at once and then send the start and end notices after
//! fixed delays. No sleep, restart or shutdown happens. Without `dbus-daemon`
//! the test says so and returns.

#![cfg(target_os = "linux")]
// An integration test is its own crate, and its fixtures sit outside `#[test]`
// functions. Tests may unwrap, expect and panic.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use barge::testing::TempDir;
use barge_machine::PowerActionKind;
use barged::{Logind, PowerBackend, TransitionEnd};

const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";

/// Each step is (starting, milliseconds to wait before sending it).
const SLEEP_STEPS: &[(bool, u64)] = &[(true, 50), (false, 300)];
/// A shutdown that starts and then ends without stopping the process.
const SHUTDOWN_FAILS: &[(bool, u64)] = &[(true, 50), (false, 100)];

/// Serves the power methods. Each answers at once, then sends its notices from a
/// thread, so the reply always comes before the first notice.
#[derive(Clone)]
struct FakeManager {
    conn: zbus::blocking::Connection,
}

impl FakeManager {
    fn notices(&self, member: &'static str, steps: &'static [(bool, u64)]) {
        let conn = self.conn.clone();
        thread::spawn(move || {
            for &(starting, delay_ms) in steps {
                thread::sleep(Duration::from_millis(delay_ms));
                conn.emit_signal::<&str, _, _, _, _>(
                    None,
                    LOGIND_PATH,
                    LOGIND_MANAGER,
                    member,
                    &starting,
                )
                .expect("the fake emits a notice");
            }
        });
    }
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl FakeManager {
    fn suspend(&self, _interactive: bool) {
        self.notices("PrepareForSleep", SLEEP_STEPS);
    }

    fn reboot(&self, _interactive: bool) {
        self.notices("PrepareForShutdown", SHUTDOWN_FAILS);
    }

    fn power_off(&self, _interactive: bool) {
        self.notices("PrepareForShutdown", SHUTDOWN_FAILS);
    }
}

/// A `dbus-daemon` that stops when dropped.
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

/// Starts a private bus and returns its address with the process handle.
fn start_private_bus(dir: &TempDir) -> Option<(PrivateBus, String)> {
    let socket = dir.path().join("bus");
    let config = dir.path().join("bus.conf");
    fs::write(
        &config,
        BUS_CONFIG.replace(
            "<auth>EXTERNAL</auth>",
            &format!(
                "<listen>unix:path={}</listen>\n  <auth>EXTERNAL</auth>",
                socket.display()
            ),
        ),
    )
    .expect("the bus config is written");
    let mut child = Command::new("dbus-daemon")
        .arg("--config-file")
        .arg(&config)
        .arg("--nofork")
        .arg("--print-address=1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut first = String::new();
    BufReader::new(stdout)
        .read_line(&mut first)
        .expect("dbus-daemon prints its address");
    let address = first.trim().to_string();
    assert!(
        address.starts_with("unix:"),
        "unexpected address {address:?}"
    );
    Some((PrivateBus { child }, address))
}

#[test]
fn logind_notices_and_the_barrier_work_on_a_real_bus() {
    let dir = TempDir::new("bus-test").expect("a temporary directory");
    let Some((_bus, address)) = start_private_bus(&dir) else {
        eprintln!("skipped: dbus-daemon is not installed, so there is no bus to test against");
        return;
    };
    // This is the only test in this binary, so no other thread reads the
    // environment while it is set.
    std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", &address);

    // The fake logind owns the well-known name on the private bus.
    let logind_conn = zbus::blocking::Connection::system().expect("the fake connects");
    logind_conn
        .request_name("org.freedesktop.login1")
        .expect("the fake takes logind's name");
    let manager = FakeManager {
        conn: logind_conn.clone(),
    };
    logind_conn
        .object_server()
        .at(LOGIND_PATH, manager)
        .expect("the fake serves the manager");

    let stop = AtomicBool::new(false);
    let backend = Logind;

    // 1. A first action. Its perform sets up the daemon's subscription and marker,
    //    and it ends on the fake's resume notice.
    let first = backend
        .perform(PowerActionKind::Sleep)
        .expect("the first sleep is accepted: the marker came back on the bus");
    assert_eq!(first.wait(&stop), TransitionEnd::Completed);

    // 2. An earlier sleep that already finished, delivered before the next call.
    //    Its notices must not settle the next sleep. The next sleep's resume comes
    //    300 ms after its start, so the transition may not end before that.
    logind_conn
        .emit_signal::<&str, _, _, _, _>(
            None,
            LOGIND_PATH,
            LOGIND_MANAGER,
            "PrepareForSleep",
            &true,
        )
        .expect("the earlier start is sent");
    logind_conn
        .emit_signal::<&str, _, _, _, _>(
            None,
            LOGIND_PATH,
            LOGIND_MANAGER,
            "PrepareForSleep",
            &false,
        )
        .expect("the earlier end is sent");
    thread::sleep(Duration::from_millis(100));

    let started = Instant::now();
    let second = backend
        .perform(PowerActionKind::Sleep)
        .expect("the second sleep is accepted");
    assert_eq!(second.wait(&stop), TransitionEnd::Completed);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300),
        "the transition ended after {elapsed:?}, before the new sleep resumed: \
         the earlier notices settled it"
    );

    // 3. A shutdown that starts and then ends without stopping the process.
    let shutdown = backend
        .perform(PowerActionKind::Shutdown)
        .expect("the shutdown is accepted");
    match shutdown.wait(&stop) {
        TransitionEnd::Failed(reason) => assert!(
            reason.contains("without stopping"),
            "unexpected failure reason {reason:?}"
        ),
        other => panic!("a shutdown that ends without stopping must fail, got {other:?}"),
    }
}
