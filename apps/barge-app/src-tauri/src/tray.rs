//! The native menu-bar item. Its contents come from [`menu_plan`]; this module
//! applies the plan and runs polls and actions off the event loop.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{
    commands::{
        local::{self, DoctorState},
        machines::{self, MachineState, NotifierState, PendingPairState},
        window,
    },
    machine_state::FAST_POLL_MS,
    machines::{now_ms, Observations},
    menu_plan::{self, Entry, Storage},
    network::{self, NetworkSummary},
    preferences::Store,
    storage,
    work::{self, WorkMenuState},
};
use barge_machine::Machine;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIcon,
    AppHandle, Emitter, Manager, Wry,
};
use tokio::sync::oneshot;

/// What the background loops last saw. The menu reads it each second.
struct Shared {
    storage: Storage,
    work: WorkMenuState,
    network: NetworkSummary,
    install_issue: Option<&'static str>,
    action_error: String,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            storage: Storage::Checking,
            work: WorkMenuState::Checking,
            network: NetworkSummary::Checking,
            install_issue: None,
            action_error: String::new(),
        }
    }
}

type SharedState = Arc<Mutex<Shared>>;
type PollReply = oneshot::Sender<Result<(), String>>;

#[derive(Default)]
struct PollState {
    wake: bool,
    replies: Vec<PollReply>,
    last_result: Option<Result<(), String>>,
}

/// Requests all go to the tray's single worker. Requests made during a poll
/// are answered by the following cycle, which can observe the completed action.
#[derive(Clone, Default)]
pub struct MachinePoll(Arc<(Mutex<PollState>, Condvar)>);

impl MachinePoll {
    pub async fn refresh(&self) -> Result<(), String> {
        let (reply, received) = oneshot::channel();
        self.wake(Some(reply));
        received
            .await
            .map_err(|_| "Machine poll unavailable".to_owned())?
    }

    fn wake(&self, reply: Option<PollReply>) {
        let (lock, ready) = &*self.0;
        if let Ok(mut state) = lock.lock() {
            state.wake = true;
            state.replies.extend(reply);
            ready.notify_one();
        }
    }

    fn wait(&self, interval: Duration) -> Option<Vec<PollReply>> {
        let (lock, ready) = &*self.0;
        let (mut state, _) = ready
            .wait_timeout_while(lock.lock().ok()?, interval, |state| !state.wake)
            .ok()?;
        state.wake = false;
        Some(std::mem::take(&mut state.replies))
    }

    pub fn last_result(&self) -> Option<Result<(), String>> {
        let (lock, _) = &*self.0;
        lock.lock().ok()?.last_result.clone()
    }

    fn complete(&self, result: Result<(), String>, replies: Vec<PollReply>) {
        let (lock, _) = &*self.0;
        if let Ok(mut state) = lock.lock() {
            state.last_result = Some(result.clone());
        }
        for reply in replies {
            let _ = reply.send(result.clone());
        }
    }
}

/// The menu as last built. It is rebuilt only when its items change; a
/// countdown or a count of issues only updates the labels in place.
#[derive(Default)]
struct Rendered {
    keys: Vec<String>,
    items: HashMap<String, MenuItem<Wry>>,
}

fn refresh_interval(app: &AppHandle) -> u64 {
    app.state::<Store>()
        .get()
        .map_or(10, |value| value.refresh_interval)
}

/// Joins the errors that should show in the menu's error row.
pub fn error_text(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Take the idle stops that are due after this poll and stop each machine a
/// fresh check still reports idle. The recheck and the stop are passed in so
/// the poll's decision is tested without a daemon or a subprocess; the returned
/// lines are what the poller logs. A refresh that failed observes nothing, so it
/// claims and stops nothing.
///
/// The recheck only reduces the race with a run admitted between it and the
/// host-side stop, as [`crate::machines::recheck_idle_stop`] records; it does not
/// close it.
fn run_idle_stops<Recheck, Stop, E>(
    observations: &Mutex<Observations>,
    refreshed: bool,
    now: u64,
    mut recheck: Recheck,
    mut stop: Stop,
) -> Vec<String>
where
    Recheck: FnMut(&Machine) -> bool,
    Stop: FnMut(&Machine) -> Result<(), E>,
    E: std::fmt::Display,
{
    if !refreshed {
        return Vec::new();
    }
    let due = observations
        .lock()
        .map(|mut store| store.take_idle_stops(now))
        .unwrap_or_default();
    let mut log = Vec::new();
    for machine in due {
        if !recheck(&machine) {
            continue;
        }
        match stop(&machine) {
            Ok(()) => log.push(format!("stopped idle machine {}", machine.name())),
            Err(error) => log.push(format!(
                "could not stop idle machine {}: {error}",
                machine.name()
            )),
        }
    }
    log
}

pub fn start(app: &AppHandle, icon: tauri::image::Image<'static>) -> tauri::Result<()> {
    let shared: SharedState = SharedState::default();
    let click_shared = shared.clone();
    let tray = tauri::tray::TrayIconBuilder::new()
        .icon_templated(icon)
        .tooltip("Barge")
        .show_menu_on_left_click(true)
        .on_menu_event(move |app, event| {
            handle(app, event.id().as_ref(), &click_shared);
        })
        .build(app)?;

    let summary_app = app.clone();
    let summary_shared = shared.clone();
    std::thread::spawn(move || {
        let mut work_poll = WorkPoll::default();
        loop {
            let storage = read_storage();
            let visible = summary_app
                .get_webview_window("main")
                .is_some_and(|window| window.is_visible().unwrap_or(false));
            let work = if work_poll.due(visible, Instant::now()) {
                let work = read_work(&summary_app);
                work_poll.record(Instant::now());
                Some(work)
            } else {
                None
            };
            let (network, install_issue) = read_network();
            if let Ok(mut state) = summary_shared.lock() {
                state.storage = storage;
                if let Some(work) = work {
                    state.work = work;
                }
                state.network = network;
                state.install_issue = install_issue;
            }
            std::thread::sleep(Duration::from_secs(refresh_interval(&summary_app)));
        }
    });

    let poll_app = app.clone();
    std::thread::spawn(move || {
        let observations = poll_app.state::<MachineState>().0.clone();
        let pending = poll_app.state::<PendingPairState>().0.clone();
        let notifier = poll_app.state::<NotifierState>().0.clone();
        let poll = poll_app.state::<MachinePoll>();
        let mut interval = Duration::ZERO;
        while let Some(replies) = poll.wait(interval) {
            let result = crate::machines::refresh_all(&observations, &pending, notifier.as_ref());
            for line in run_idle_stops(
                &observations,
                result.is_ok(),
                now_ms(),
                |machine| crate::machines::recheck_idle_stop(&observations, machine),
                barge_machine::stop_configured,
            ) {
                eprintln!("barge: {line}");
            }
            if let Ok(prompts) = pending.lock().map(|store| store.snapshot()) {
                let _ = poll_app.emit("pending-pairs-changed", &prompts);
            }
            poll.complete(result, replies);
            let _ = poll_app.emit("machines-changed", ());
            let waiting = observations
                .lock()
                .is_ok_and(|store| store.any_waiting(now_ms()));
            interval = if waiting {
                Duration::from_millis(FAST_POLL_MS)
            } else {
                Duration::from_secs(refresh_interval(&poll_app))
            };
        }
    });

    let render_app = app.clone();
    std::thread::spawn(move || {
        let mut rendered = Rendered::default();
        loop {
            let entries = plan(&render_app, &shared);
            if let Err(error) = render(&render_app, &tray, &mut rendered, &entries) {
                eprintln!("Barge could not update its menu: {error}");
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    Ok(())
}

// The menu still shows Work counts while the window is closed. Keep them
// reasonably fresh without querying every daemon on each summary interval.
#[derive(Default)]
struct WorkPoll {
    last: Option<Instant>,
}

impl WorkPoll {
    fn due(&self, visible: bool, now: Instant) -> bool {
        visible
            || self
                .last
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(300))
    }

    fn record(&mut self, now: Instant) {
        self.last = Some(now);
    }
}

fn read_storage() -> Storage {
    barge::Barge::open_read_only()
        .map_err(|error| error.to_string())
        .and_then(|account| storage::volumes(&account).map_err(|error| error.to_string()))
        .map_or_else(Storage::Unavailable, Storage::Volumes)
}

fn read_work(app: &AppHandle) -> WorkMenuState {
    let skip = crate::machines::service_poll_skips(&app.state::<MachineState>().0);
    let account = barge::Barge::open_read_only().map_err(|error| error.to_string());
    let registry = barge_machine::Registry::discover().map_err(|error| error.to_string());
    work::read_menu_state(
        account.as_ref().map_err(Clone::clone),
        registry.as_ref().map_err(Clone::clone),
        &skip,
    )
}

fn read_network() -> (NetworkSummary, Option<&'static str>) {
    let paths = match barge_gateway::Paths::production() {
        Ok(paths) => paths,
        Err(error) => return (NetworkSummary::Unavailable(error.to_string()), None),
    };
    let install = network::inspect_install(&paths.state, std::path::Path::new("/"));
    let issue = match install.state {
        "partial" => Some("Partial install"),
        "error" => Some("Install status unavailable"),
        "not_installed" => Some("Not installed"),
        _ => None,
    };
    (
        tauri::async_runtime::block_on(network::read_summary(&paths.control)),
        issue,
    )
}

/// The menu as it stands now: machines are read at the current time, so a
/// countdown or a timeout moves without waiting for the next poll.
fn plan(app: &AppHandle, shared: &SharedState) -> Vec<Entry> {
    let now = now_ms();
    let (storage, work, network, install_issue, action_error) = match shared.lock() {
        Ok(state) => (
            state.storage.clone(),
            state.work.clone(),
            state.network.clone(),
            state.install_issue,
            state.action_error.clone(),
        ),
        Err(_) => (
            Storage::Checking,
            WorkMenuState::Checking,
            NetworkSummary::Checking,
            None,
            String::new(),
        ),
    };
    let last_result = app.state::<MachinePoll>().last_result();
    let machines_checked = last_result.is_some();
    let poll_error = last_result
        .and_then(Result::err)
        .map(|error| format!("Could not read machines: {error}"))
        .unwrap_or_default();
    let doctor = app
        .state::<DoctorState>()
        .0
        .lock()
        .ok()
        .map(|status| status.clone());
    let findings = doctor
        .as_ref()
        .and_then(|status| status.observation.as_ref().map(|value| value.findings));
    let doctor_error = doctor
        .and_then(|status| status.error)
        .map(|error| format!("Doctor: {error}"))
        .unwrap_or_default();
    let machines = app
        .state::<MachineState>()
        .0
        .lock()
        .map(|store| store.snapshot(now))
        .unwrap_or_default();
    let error = error_text(&[
        poll_error.as_str(),
        action_error.as_str(),
        doctor_error.as_str(),
    ]);
    menu_plan::plan(&menu_plan::Input {
        storage: &storage,
        findings,
        machines: &machines,
        machines_checked,
        machines_failed: !poll_error.is_empty(),
        work: &work,
        network: &network,
        install_issue,
        error: &error,
        now_ms: now,
    })
}

fn render(
    app: &AppHandle,
    tray: &TrayIcon,
    rendered: &mut Rendered,
    entries: &[Entry],
) -> tauri::Result<()> {
    let keys: Vec<String> = entries
        .iter()
        .map(|entry| match entry {
            Entry::Item(item) => item.id.clone(),
            Entry::Separator => "-".into(),
        })
        .collect();
    if rendered.keys == keys {
        for entry in entries {
            if let Entry::Item(item) = entry {
                if let Some(menu_item) = rendered.items.get(&item.id) {
                    menu_item.set_text(&item.label)?;
                }
            }
        }
        return Ok(());
    }
    let menu = Menu::new(app)?;
    let mut items = HashMap::new();
    for entry in entries {
        match entry {
            Entry::Separator => menu.append(&PredefinedMenuItem::separator(app)?)?,
            Entry::Item(item) => {
                let menu_item =
                    MenuItem::with_id(app, &item.id, &item.label, item.enabled, None::<&str>)?;
                menu.append(&menu_item)?;
                items.insert(item.id.clone(), menu_item);
            }
        }
    }
    tray.set_menu(Some(menu))?;
    *rendered = Rendered { keys, items };
    Ok(())
}

fn handle(app: &AppHandle, id: &str, shared: &SharedState) {
    match id {
        "quit" => app.exit(0),
        "open" => show_view(app, None),
        "settings" => show_view(app, Some("settings")),
        "area:storage" | "storage" => show_view(app, Some("storage")),
        "area:machines" => show_view(app, Some("machines")),
        "area:work" => show_view(app, Some("work")),
        "area:network" => show_view(app, Some("network")),
        _ if id.starts_with("storage:") => show_view(app, Some("storage")),
        _ => {
            if let Some((action, name)) = id.split_once(':') {
                run_action(app, action, name, shared);
            }
        }
    }
}

fn show_view(app: &AppHandle, view: Option<&'static str>) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = window::show(&app, view) {
            eprintln!("Barge could not open its window: {error}");
        }
    });
}

fn run_action(app: &AppHandle, action: &str, name: &str, shared: &SharedState) {
    let app = app.clone();
    let action = action.to_owned();
    let name = name.to_owned();
    let shared = shared.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let is_vm = app
            .state::<MachineState>()
            .0
            .lock()
            .ok()
            .is_some_and(|store| {
                store
                    .snapshot(now_ms())
                    .iter()
                    .any(|machine| machine.name == name && machine.kind == "vm")
            });
        let label = match action.as_str() {
            "restart" => Some("Restart"),
            "shutdown" if is_vm => Some("Stop"),
            "shutdown" => Some("Shut down"),
            _ => None,
        };
        if label.is_some_and(|label| !confirm(&name, label)) {
            return;
        }
        let result = if action == "moonlight" {
            local::launch_moonlight()
        } else {
            let observations = &app.state::<MachineState>().0;
            // Record the click before the send, so the next time the menu opens
            // it shows the wait instead of waiting for a poll.
            if let Some(clicked) = machines::clicked(&action, now_ms()) {
                if let Ok(mut store) = observations.lock() {
                    store.begin(&name, clicked);
                }
                let _ = app.emit("machines-changed", ());
            }
            let outcome = machines::action(observations, &name, &action);
            let _ = app.emit("machines-changed", ());
            app.state::<MachinePoll>().wake(None);
            outcome
        };
        if let Ok(mut state) = shared.lock() {
            state.action_error = result
                .err()
                .map_or_else(String::new, |error| format!("{name}: {error}"));
        }
    });
}

fn confirm(name: &str, operation: &str) -> bool {
    // Arguments are passed separately rather than interpolated into AppleScript.
    let script = "on run argv\nset targetName to item 1 of argv\nset actionName to item 2 of argv\ndisplay dialog (actionName & \" \" & targetName & \"? This interrupts work on the machine.\") buttons {\"Cancel\", actionName} default button 1 cancel button 1 with title \"Barge\"\nend run";
    std::process::Command::new("osascript")
        .args(["-e", script, "--", name, operation])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::{error_text, run_idle_stops, MachinePoll, WorkPoll};
    use crate::machines::{Observations, Poll};
    use barge_machine::{Machine, PowerState, State};
    use std::cell::Cell;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tokio::sync::oneshot;

    const T0: u64 = 1_000_000;

    #[test]
    fn work_poll_slows_when_window_closed_and_resumes_when_open() {
        let mut poll = WorkPoll::default();
        let start = Instant::now();
        assert!(poll.due(false, start));
        poll.record(start);
        assert!(!poll.due(false, start + Duration::from_secs(299)));
        assert!(poll.due(false, start + Duration::from_secs(300)));
        assert!(poll.due(true, start + Duration::from_secs(1)));
        poll.record(start + Duration::from_secs(1));
        assert!(!poll.due(false, start + Duration::from_secs(300)));
    }

    #[test]
    fn requests_during_a_poll_share_the_next_cycle() {
        let poll = MachinePoll::default();
        let first_cycle = poll.wait(Duration::ZERO).unwrap();
        let (reply_a, mut received_a) = oneshot::channel();
        let (reply_b, mut received_b) = oneshot::channel();
        poll.wake(Some(reply_a));
        poll.wake(Some(reply_b));
        poll.complete(Ok(()), first_cycle);
        assert!(matches!(
            received_a.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            received_b.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let next_cycle = poll.wait(Duration::ZERO).unwrap();
        assert_eq!(next_cycle.len(), 2);
        poll.complete(Err("unreadable registry".into()), next_cycle);
        assert_eq!(
            received_a.try_recv().unwrap(),
            Err("unreadable registry".into())
        );
        assert_eq!(
            received_b.try_recv().unwrap(),
            Err("unreadable registry".into())
        );
        assert!(poll.wait(Duration::ZERO).unwrap().is_empty());
    }

    #[test]
    fn error_row_joins_only_the_errors_that_exist() {
        assert_eq!(error_text(&["", "", ""]), "");
        assert_eq!(error_text(&["poll", "", "doctor"]), "poll · doctor");
    }

    fn stop_machine(name: &str) -> Machine {
        Machine::new(name, "127.0.0.1", "00:11:22:33:44:55")
            .unwrap()
            .with_stop_command(Some(vec!["true".into()]))
            .unwrap()
            .with_idle_stop_s(Some(60))
            .unwrap()
    }

    fn awake_poll(machine: &Machine, at: u64) -> Poll {
        Poll {
            machine: machine.clone(),
            lan: true,
            path: None,
            started_at_ms: at,
            result: Ok(State::new(PowerState::Awake, at)),
        }
    }

    fn stop_ok(_: &Machine) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn a_failed_refresh_takes_and_stops_nothing() {
        let pc = stop_machine("pc");
        let observations = Mutex::new(Observations::default());
        observations
            .lock()
            .unwrap()
            .apply(vec![awake_poll(&pc, T0)]);

        let rechecks = Cell::new(0);
        let log = run_idle_stops(
            &observations,
            false,
            T0 + 60_000,
            |_| {
                rechecks.set(rechecks.get() + 1);
                true
            },
            stop_ok,
        );
        assert!(log.is_empty());
        assert_eq!(rechecks.get(), 0);

        // Nothing was claimed either, so the next good poll takes the same stop.
        let log = run_idle_stops(&observations, true, T0 + 60_000, |_| true, stop_ok);
        assert_eq!(log, ["stopped idle machine pc"]);
    }

    #[test]
    fn a_machine_whose_recheck_fails_is_left_for_a_later_poll() {
        let pc = stop_machine("pc");
        let observations = Mutex::new(Observations::default());
        observations
            .lock()
            .unwrap()
            .apply(vec![awake_poll(&pc, T0)]);

        // A failed recheck also clears the idle mark in the real poller (tested
        // in `crate::machines`), so the machine has to earn the interval again;
        // its claim still holds off a new attempt for a minute.
        let log = run_idle_stops(&observations, true, T0 + 60_000, |_| false, stop_ok);
        assert!(log.is_empty());

        // The minute since the claim has not passed.
        let log = run_idle_stops(&observations, true, T0 + 119_999, |_| true, stop_ok);
        assert!(log.is_empty());

        // Still idle, and now the claim has expired: the stop runs once.
        let log = run_idle_stops(&observations, true, T0 + 120_000, |_| true, stop_ok);
        assert_eq!(log, ["stopped idle machine pc"]);
    }

    #[test]
    fn only_a_machine_whose_recheck_passes_is_stopped_once() {
        let (pc, vm) = (stop_machine("pc"), stop_machine("vm"));
        let observations = Mutex::new(Observations::default());
        observations
            .lock()
            .unwrap()
            .apply(vec![awake_poll(&pc, T0), awake_poll(&vm, T0)]);

        let log = run_idle_stops(
            &observations,
            true,
            T0 + 60_000,
            |machine| machine.name() == "pc",
            stop_ok,
        );
        assert_eq!(log, ["stopped idle machine pc"]);

        // Both claims are spent, the skipped one too, so the next poll in the
        // same minute stops neither.
        let log = run_idle_stops(&observations, true, T0 + 60_000, |_| true, stop_ok);
        assert!(log.is_empty());
    }

    #[test]
    fn a_failed_stop_is_reported_and_the_other_machines_still_stop() {
        let (pc, vm) = (stop_machine("pc"), stop_machine("vm"));
        let observations = Mutex::new(Observations::default());
        observations
            .lock()
            .unwrap()
            .apply(vec![awake_poll(&pc, T0), awake_poll(&vm, T0)]);

        let log = run_idle_stops(
            &observations,
            true,
            T0 + 60_000,
            |_| true,
            |machine: &Machine| {
                if machine.name() == "pc" {
                    Err("stop command for pc exited with 1")
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            log,
            [
                "could not stop idle machine pc: stop command for pc exited with 1",
                "stopped idle machine vm",
            ]
        );
    }
}
