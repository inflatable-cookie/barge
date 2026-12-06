//! What the native menu shows, as a plan.
//!
//! Four area summary lines sit at the top, each opening its view. Below them,
//! each registered machine has a disabled header and only the clickable actions
//! its state offers (see [`machine_state`]). The tray applies the plan; the
//! tests here pin which items exist for each state.

use crate::machine_state::{self, Offer, Phase};
use crate::machines::MachineView;
use crate::network::NetworkSummary;
use crate::storage::{Presence, VolumeSummary};
use crate::work::WorkMenuState;

/// What the storage read last returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Storage {
    #[default]
    Checking,
    Unavailable(String),
    Volumes(Vec<VolumeSummary>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub label: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Item(Item),
    Separator,
}

pub struct Input<'a> {
    pub storage: &'a Storage,
    /// Findings from the last doctor result, or `None` when doctor has not run.
    pub findings: Option<usize>,
    pub machines: &'a [MachineView],
    pub work: &'a WorkMenuState,
    pub network: &'a NetworkSummary,
    /// The error row's text. Empty hides the row.
    pub error: &'a str,
    pub now_ms: u64,
}

pub fn plan(input: &Input) -> Vec<Entry> {
    let mut entries = vec![
        enabled("area:storage".into(), storage_line(input), true),
        enabled("area:machines".into(), machines_line(input.machines), true),
        enabled("area:work".into(), work_line(input.work), true),
        enabled("area:network".into(), network_line(input.network), true),
    ];
    for machine in input.machines {
        let is_vm = machine.kind == "vm";
        entries.push(Entry::Separator);
        entries.push(enabled(
            format!("header:{}", machine.name),
            format!(
                "{} — {}",
                machine.name,
                machine_header_label(&machine.status, is_vm, input.now_ms)
            ),
            false,
        ));
        entries.extend(machine.status.offers.iter().map(|offer| {
            let (action, label) = offer_text(*offer, is_vm);
            enabled(format!("{action}:{}", machine.name), label.into(), true)
        }));
    }
    if !input.error.is_empty() {
        entries.push(Entry::Separator);
        entries.push(enabled("error".into(), input.error.into(), false));
    }
    entries.extend([
        Entry::Separator,
        enabled("open".into(), "Open Barge".into(), true),
        enabled("settings".into(), "Settings…".into(), true),
        enabled("quit".into(), "Quit".into(), true),
    ]);
    entries
}

fn storage_line(input: &Input) -> String {
    let issues = match input.findings {
        Some(count) if count > 0 => format!(" · {}", plural(count, "issue", "issues")),
        _ => String::new(),
    };
    match input.storage {
        Storage::Checking => "Storage · Checking…".into(),
        Storage::Unavailable(error) => format!("Storage · Unavailable ({error})"),
        Storage::Volumes(volumes) if volumes.is_empty() => {
            format!("Storage · No volumes{issues}")
        }
        Storage::Volumes(volumes) => {
            let disks: Vec<&VolumeSummary> = volumes.iter().filter(|v| !v.is_ram).collect();
            let primary = if disks.is_empty() {
                volumes.iter().collect::<Vec<_>>()
            } else {
                disks
            };
            let present_free: Vec<u64> = primary
                .iter()
                .filter(|v| v.presence == Presence::Present)
                .filter_map(|v| v.free_bytes)
                .collect();
            if !present_free.is_empty() {
                let total_free: u64 = present_free.into_iter().sum();
                format!("Storage · {} free{issues}", format_gib(total_free))
            } else if primary.iter().any(|v| v.presence == Presence::Mismatch) {
                format!("Storage · Mismatch{issues}")
            } else {
                format!("Storage · Absent{issues}")
            }
        }
    }
}

fn machines_line(machines: &[MachineView]) -> String {
    if machines.is_empty() {
        return "Machines · None".into();
    }
    let awake = machines
        .iter()
        .filter(|machine| machine.status.phase == Phase::Awake)
        .count();
    format!("Machines · {awake} awake")
}

fn work_line(work: &WorkMenuState) -> String {
    match work {
        WorkMenuState::Checking => "Work · Checking…".into(),
        WorkMenuState::Unavailable(_) => "Work · Unavailable".into(),
        WorkMenuState::Ready {
            active_runs,
            running_services,
            active_containers,
            partial_error,
        } => {
            let mut parts = Vec::new();
            if *active_runs > 0 {
                parts.push(plural(*active_runs, "run", "runs"));
            }
            if *running_services > 0 {
                parts.push(plural(*running_services, "service", "services"));
            }
            if *active_containers > 0 {
                parts.push(plural(*active_containers, "container", "containers"));
            }
            if parts.is_empty() {
                if partial_error.is_some() {
                    "Work · Unavailable".into()
                } else {
                    "Work · Idle".into()
                }
            } else if partial_error.is_some() {
                format!("Work · {} (incomplete)", parts.join(", "))
            } else {
                format!("Work · {}", parts.join(", "))
            }
        }
    }
}

fn network_line(network: &NetworkSummary) -> String {
    match network {
        NetworkSummary::Checking => "Network · Checking…".into(),
        NetworkSummary::Down => "Network · gateway down".into(),
        NetworkSummary::Up { routes, .. } => {
            format!(
                "Network · gateway up, {}",
                plural(*routes, "route", "routes")
            )
        }
        NetworkSummary::Unavailable(_) => "Network · gateway unavailable".into(),
    }
}

fn format_gib(bytes: u64) -> String {
    let gib = bytes as f64 / 1024_f64.powi(3);
    if gib >= 10.0 {
        format!("{gib:.0} GiB")
    } else {
        format!("{gib:.1} GiB")
    }
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn machine_header_label(status: &machine_state::Status, is_vm: bool, now_ms: u64) -> String {
    let label = machine_state::label(status, now_ms);
    if !is_vm {
        return label;
    }
    if label == "Shutting down…" {
        return "Stopping…".into();
    }
    if let Some(rest) = label.strip_prefix("Shutting down ") {
        return format!("Stopping {rest}");
    }
    label
}

fn offer_text(offer: Offer, is_vm: bool) -> (&'static str, &'static str) {
    match offer {
        Offer::Wake => ("wake", "Wake"),
        Offer::Sleep => ("sleep", "Sleep"),
        Offer::Restart => ("restart", "Restart…"),
        Offer::Shutdown if is_vm => ("shutdown", "Stop…"),
        Offer::Shutdown => ("shutdown", "Shut down…"),
        Offer::Cancel => ("cancel", "Cancel"),
        Offer::Moonlight => ("moonlight", "Open Moonlight"),
    }
}

fn enabled(id: String, label: String, enabled: bool) -> Entry {
    Entry::Item(Item { id, label, enabled })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine_state::{self, Input as StateInput, LastAction, Status};
    use barge_machine::{Pending, PowerActionKind, PowerState, State};

    const NOW: u64 = 1_000_000;

    fn machine(
        name: &str,
        observation: Option<State>,
        reachable: bool,
        action: Option<LastAction>,
    ) -> MachineView {
        machine_with_kind(name, "machine", observation, reachable, action)
    }

    fn machine_with_kind(
        name: &str,
        kind: &'static str,
        observation: Option<State>,
        reachable: bool,
        action: Option<LastAction>,
    ) -> MachineView {
        let status: Status = machine_state::status(&StateInput {
            now_ms: NOW,
            reachable,
            observation: observation.as_ref(),
            seen_at_ms: observation.as_ref().map(|_| NOW),
            last_action: action,
        });
        let keep_awake_until_unix_ms = observation.as_ref().and_then(|state| {
            state.keep_awake_until_unix_ms.map(|deadline| {
                NOW.saturating_add(deadline.saturating_sub(state.observed_at_unix_ms))
            })
        });
        MachineView {
            name: name.into(),
            kind,
            vm_provider: if kind == "vm" {
                Some("tart".into())
            } else {
                None
            },
            platform: None,
            display_only: false,
            presence_supported: true,
            stop_command: None,
            idle_stop_s: None,
            hostname: "linux-pc.local".into(),
            mac: "00:11:22:33:44:55".into(),
            mode: "lan",
            paired: true,
            address: "linux-pc.local".into(),
            daemon_port: 9777,
            reachable,
            error: None,
            seen_at_unix_ms: observation.map(|_| NOW),
            keep_awake_until_unix_ms,
            presence_override: false,
            presence_override_expires_at_unix_ms: None,
            presence_hold_until_unix_ms: None,
            status,
        }
    }

    fn awake() -> State {
        State::new(PowerState::Awake, NOW)
    }

    fn volume() -> VolumeSummary {
        VolumeSummary {
            name: "Stash".into(),
            presence: Presence::Present,
            free_bytes: Some(857 * 1024 * 1024 * 1024),
            is_ram: false,
        }
    }

    fn plan_for(machines: &[MachineView], findings: Option<usize>, error: &str) -> Vec<Entry> {
        let storage = Storage::Volumes(vec![volume()]);
        let work = WorkMenuState::Ready {
            active_runs: 0,
            running_services: 2,
            active_containers: 0,
            partial_error: None,
        };
        let network = NetworkSummary::Up {
            hosted_by_barge: true,
            routes: 29,
        };
        plan(&Input {
            storage: &storage,
            findings,
            machines,
            work: &work,
            network: &network,
            error,
            now_ms: NOW,
        })
    }

    fn ids(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                Entry::Item(item) => item.id.clone(),
                Entry::Separator => "-".into(),
            })
            .collect()
    }

    fn labels(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Item(item) => Some(item.label.clone()),
                Entry::Separator => None,
            })
            .collect()
    }

    fn machine_ids(entries: &[Entry]) -> Vec<String> {
        let all = ids(entries);
        let start = all.iter().position(|id| id.starts_with("header:")).unwrap();
        let end = all.iter().position(|id| id == "open").unwrap();
        all[start..end]
            .iter()
            .filter(|id| *id != "-")
            .cloned()
            .collect()
    }

    #[test]
    fn four_area_summary_lines_sit_at_the_top() {
        let entries = plan_for(&[machine("linux-pc", Some(awake()), true, None)], None, "");
        assert_eq!(
            ids(&entries)[..4],
            ["area:storage", "area:machines", "area:work", "area:network"]
        );
        assert_eq!(
            labels(&entries)[..4],
            [
                "Storage · 857 GiB free",
                "Machines · 1 awake",
                "Work · 2 services",
                "Network · gateway up, 29 routes",
            ]
        );
    }

    #[test]
    fn an_awake_machine_shows_only_its_clickable_actions() {
        let entries = plan_for(&[machine("linux-pc", Some(awake()), true, None)], None, "");
        assert_eq!(
            ids(&entries),
            vec![
                "area:storage",
                "area:machines",
                "area:work",
                "area:network",
                "-",
                "header:linux-pc",
                "sleep:linux-pc",
                "restart:linux-pc",
                "shutdown:linux-pc",
                "moonlight:linux-pc",
                "-",
                "open",
                "settings",
                "quit",
            ]
        );
        assert!(labels(&entries).contains(&"linux-pc — Awake".to_string()));
        assert!(labels(&entries).contains(&"Shut down…".to_string()));
    }

    #[test]
    fn a_vm_uses_stop_instead_of_shut_down() {
        let entries = plan_for(
            &[machine_with_kind(
                "macos-vm",
                "vm",
                Some(awake()),
                true,
                None,
            )],
            None,
            "",
        );
        assert!(labels(&entries).contains(&"Stop…".to_string()));
        assert!(!labels(&entries).contains(&"Shut down…".to_string()));
    }

    #[test]
    fn an_offline_machine_offers_wake_and_nothing_else() {
        let entries = plan_for(&[machine("linux-pc", Some(awake()), false, None)], None, "");
        assert_eq!(
            machine_ids(&entries),
            vec!["header:linux-pc", "wake:linux-pc"]
        );
        assert!(labels(&entries).contains(&"linux-pc — Offline".to_string()));
    }

    #[test]
    fn a_pending_action_shows_its_countdown_and_cancel() {
        let state = State::new(PowerState::Awake, NOW).with_pending(Some(Pending {
            action: PowerActionKind::Sleep,
            deadline_unix_ms: NOW + 12_000,
        }));
        let entries = plan_for(&[machine("linux-pc", Some(state), true, None)], None, "");
        assert_eq!(
            machine_ids(&entries),
            vec!["header:linux-pc", "cancel:linux-pc"]
        );
        assert!(labels(&entries).contains(&"linux-pc — Sleeping in 12 s".to_string()));
    }

    #[test]
    fn the_storage_line_names_issues_only_when_there_are_findings() {
        let clean = plan_for(&[], Some(0), "");
        assert_eq!(labels(&clean)[0], "Storage · 857 GiB free");
        let dirty = plan_for(&[], Some(1), "");
        assert_eq!(labels(&dirty)[0], "Storage · 857 GiB free · 1 issue");
        let many = plan_for(&[], Some(3), "");
        assert!(labels(&many)[0].ends_with("· 3 issues"));
        let unknown = plan_for(&[], None, "");
        assert!(!labels(&unknown)[0].contains("issue"));
    }

    #[test]
    fn work_and_network_idle_and_down_states_render_cleanly() {
        let storage = Storage::Volumes(Vec::new());
        let work = WorkMenuState::Ready {
            active_runs: 0,
            running_services: 0,
            active_containers: 0,
            partial_error: None,
        };
        let network = NetworkSummary::Down;
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            work: &work,
            network: &network,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(
            labels(&entries)[..4],
            [
                "Storage · No volumes",
                "Machines · None",
                "Work · Idle",
                "Network · gateway down",
            ]
        );
    }

    #[test]
    fn work_errors_never_render_as_idle() {
        let storage = Storage::Volumes(Vec::new());
        let network = NetworkSummary::Down;
        let partial_zero = WorkMenuState::Ready {
            active_runs: 0,
            running_services: 0,
            active_containers: 0,
            partial_error: Some("registry unreadable".into()),
        };
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            work: &partial_zero,
            network: &network,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(labels(&entries)[2], "Work · Unavailable");

        let partial_nonzero = WorkMenuState::Ready {
            active_runs: 1,
            running_services: 0,
            active_containers: 0,
            partial_error: Some("linux-pc unreachable".into()),
        };
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            work: &partial_nonzero,
            network: &network,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(labels(&entries)[2], "Work · 1 run (incomplete)");

        let unavailable = WorkMenuState::Unavailable("account unreadable".into());
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            work: &unavailable,
            network: &network,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(labels(&entries)[2], "Work · Unavailable");
    }

    #[test]
    fn headers_and_the_error_row_are_disabled_and_actions_are_enabled() {
        let entries = plan_for(
            &[machine("linux-pc", Some(awake()), true, None)],
            None,
            "boom",
        );
        for entry in &entries {
            if let Entry::Item(item) = entry {
                let disabled = item.id.starts_with("header:") || item.id == "error";
                assert_eq!(item.enabled, !disabled, "{}", item.id);
            }
        }
    }
}
