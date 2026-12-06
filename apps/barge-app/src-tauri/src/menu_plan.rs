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
    pub machines_checked: bool,
    pub machines_failed: bool,
    pub work: &'a WorkMenuState,
    pub network: &'a NetworkSummary,
    pub install_issue: Option<&'a str>,
    /// The error row's text. Empty hides the row.
    pub error: &'a str,
    pub now_ms: u64,
}

pub fn plan(input: &Input) -> Vec<Entry> {
    let mut entries = vec![
        enabled("area:storage".into(), storage_line(input), true),
        enabled("area:machines".into(), machines_line(input), true),
        enabled(
            "area:work".into(),
            work_line(input.work, input.now_ms),
            true,
        ),
        enabled(
            "area:network".into(),
            network_line(input.network, input.install_issue),
            true,
        ),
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
        entries.extend(
            machine
                .status
                .offers
                .iter()
                .filter(|offer| {
                    machine.status.phase != Phase::Checking
                        && (!input.machines_failed || **offer == Offer::Cancel)
                })
                .map(|offer| {
                    let (action, label) = offer_text(*offer, is_vm);
                    enabled(format!("{action}:{}", machine.name), label.into(), true)
                }),
        );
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
    let volumes = match input.storage {
        Storage::Checking => return "Storage · Checking…".into(),
        Storage::Unavailable(_) => return "Storage · Unavailable".into(),
        Storage::Volumes(volumes) if volumes.is_empty() => {
            return format!("Storage · No volumes{issues}")
        }
        Storage::Volumes(volumes) => volumes,
    };
    let exception = volumes
        .iter()
        .filter_map(|volume| {
            let (priority, label) = match (volume.presence, volume.free_bytes) {
                (Presence::Mismatch, _) => (5, "mount mismatch"),
                (Presence::Absent, _) if !volume.is_ram => (3, "absent"),
                (Presence::Present, Some(free))
                    if volume.floor_bytes > 0 && free <= volume.floor_bytes =>
                {
                    (4, "below floor")
                }
                (Presence::Present, Some(free))
                    if volume.reserve_bytes > 0 && free <= volume.reserve_bytes =>
                {
                    (2, "below reserve")
                }
                (Presence::Present, None) => (1, "space unavailable"),
                _ => return None,
            };
            Some((priority, &volume.name, label))
        })
        .max_by_key(|(priority, _, _)| *priority);
    if let Some((_, name, label)) = exception {
        return format!("Storage · {name} {label}{issues}");
    }
    let has_disk = volumes.iter().any(|volume| !volume.is_ram);
    let total = volumes
        .iter()
        .filter(|volume| !has_disk || !volume.is_ram)
        .filter(|volume| volume.presence == Presence::Present)
        .filter_map(|volume| volume.free_bytes)
        .reduce(u64::saturating_add);
    match total {
        Some(bytes) => format!("Storage · {} free{issues}", format_gib(bytes)),
        None => format!("Storage · RAM detached{issues}"),
    }
}

fn machines_line(input: &Input) -> String {
    if input.machines_failed {
        return "Machines · Status unavailable".into();
    }
    if input.machines.is_empty() {
        return if input.machines_checked {
            "Machines · None"
        } else {
            "Machines · Checking…"
        }
        .into();
    }
    let count_phase = |phase| {
        input
            .machines
            .iter()
            .filter(|machine| machine.status.phase == phase)
            .count()
    };
    let awake = count_phase(Phase::Awake) + count_phase(Phase::StillOn);
    let unknown = count_phase(Phase::Unknown);
    let failed = count_phase(Phase::DidNotWake) + count_phase(Phase::StillOn);
    let checking = count_phase(Phase::Checking);
    if checking == input.machines.len() {
        return "Machines · Checking…".into();
    }
    let cue = if failed > 0 {
        format!(
            " · {}",
            plural(failed, "power action failed", "power actions failed")
        )
    } else if unknown > 0 {
        format!(" · {unknown} unknown")
    } else if checking > 0 {
        format!(" · {checking} checking")
    } else {
        let waiting = input
            .machines
            .iter()
            .filter(|machine| machine.status.waiting)
            .count();
        if waiting > 0 {
            format!(" · {waiting} waiting")
        } else {
            String::new()
        }
    };
    format!("Machines · {awake} awake{cue}")
}

fn work_line(work: &WorkMenuState, now_ms: u64) -> String {
    match work {
        WorkMenuState::Checking => "Work · Checking…".into(),
        WorkMenuState::Unavailable(_) => "Work · Unavailable".into(),
        WorkMenuState::Ready {
            active_runs,
            running_services,
            active_containers,
            partial_error,
            lease_deadlines_ms,
        } => {
            let expired = lease_deadlines_ms
                .iter()
                .filter(|deadline| **deadline <= now_ms)
                .count();
            if expired > 0 {
                return format!("Work · {} expired", plural(expired, "lease", "leases"));
            }
            let expiring = lease_deadlines_ms
                .iter()
                .filter(|deadline| **deadline <= now_ms.saturating_add(5 * 60_000))
                .count();
            if expiring > 0 {
                return format!("Work · {} expiring", plural(expiring, "lease", "leases"));
            }

            let mut parts = Vec::new();
            for (count, singular, plural_label) in [
                (*running_services, "service", "services"),
                (*active_runs, "run", "runs"),
                (*active_containers, "lease", "leases"),
            ] {
                if count > 0 {
                    parts.push(plural(count, singular, plural_label));
                }
            }
            if partial_error.is_some() {
                parts.push("Services unchecked".into());
            }
            if parts.is_empty() {
                parts.push("Idle".into());
            }
            format!("Work · {}", parts.join(" · "))
        }
    }
}

fn network_line(network: &NetworkSummary, install_issue: Option<&str>) -> String {
    match network {
        NetworkSummary::Checking => "Network · Checking…".into(),
        NetworkSummary::Down => install_issue.map_or_else(
            || "Network · Gateway stopped".into(),
            |issue| format!("Network · Gateway stopped · {issue}"),
        ),
        NetworkSummary::Up { routes, .. } => {
            let cue = install_issue.unwrap_or("Gateway up");
            format!("Network · {cue} · {}", plural(*routes, "route", "routes"))
        }
        NetworkSummary::Unavailable(_) => "Network · Gateway status unavailable".into(),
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
            reserve_bytes: 0,
            floor_bytes: 0,
        }
    }

    fn plan_for(machines: &[MachineView], findings: Option<usize>, error: &str) -> Vec<Entry> {
        let storage = Storage::Volumes(vec![volume()]);
        let work = WorkMenuState::Ready {
            active_runs: 0,
            running_services: 2,
            active_containers: 0,
            partial_error: None,
            lease_deadlines_ms: Vec::new(),
        };
        let network = NetworkSummary::Up {
            hosted_by_barge: true,
            routes: 29,
        };
        plan(&Input {
            storage: &storage,
            findings,
            machines,
            machines_checked: true,
            machines_failed: false,
            work: &work,
            network: &network,
            install_issue: None,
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
                "Network · Gateway up · 29 routes",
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
            lease_deadlines_ms: Vec::new(),
        };
        let network = NetworkSummary::Down;
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            machines_checked: true,
            machines_failed: false,
            work: &work,
            network: &network,
            install_issue: None,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(
            labels(&entries)[..4],
            [
                "Storage · No volumes",
                "Machines · None",
                "Work · Idle",
                "Network · Gateway stopped",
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
            lease_deadlines_ms: Vec::new(),
        };
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            machines_checked: true,
            machines_failed: false,
            work: &partial_zero,
            network: &network,
            install_issue: None,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(labels(&entries)[2], "Work · Services unchecked");

        let partial_nonzero = WorkMenuState::Ready {
            active_runs: 1,
            running_services: 0,
            active_containers: 0,
            partial_error: Some("linux-pc unreachable".into()),
            lease_deadlines_ms: Vec::new(),
        };
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            machines_checked: true,
            machines_failed: false,
            work: &partial_nonzero,
            network: &network,
            install_issue: None,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(labels(&entries)[2], "Work · 1 run · Services unchecked");

        let unavailable = WorkMenuState::Unavailable("account unreadable".into());
        let entries = plan(&Input {
            storage: &storage,
            findings: None,
            machines: &[],
            machines_checked: true,
            machines_failed: false,
            work: &unavailable,
            network: &network,
            install_issue: None,
            error: "",
            now_ms: NOW,
        });
        assert_eq!(labels(&entries)[2], "Work · Unavailable");
    }

    #[test]
    fn a_disk_exception_is_visible_beside_a_healthy_disk() {
        let missing = VolumeSummary {
            name: "Archive".into(),
            presence: Presence::Absent,
            free_bytes: None,
            ..volume()
        };
        let input = Input {
            storage: &Storage::Volumes(vec![volume(), missing.clone()]),
            findings: None,
            machines: &[],
            machines_checked: false,
            machines_failed: false,
            work: &WorkMenuState::Checking,
            network: &NetworkSummary::Checking,
            install_issue: None,
            error: "",
            now_ms: NOW,
        };
        assert_eq!(
            labels(&plan(&input))[..4],
            [
                "Storage · Archive absent",
                "Machines · Checking…",
                "Work · Checking…",
                "Network · Checking…"
            ]
        );
        let low = VolumeSummary {
            name: "Builds".into(),
            free_bytes: Some(0),
            floor_bytes: 1,
            ..volume()
        };
        let storage = Storage::Volumes(vec![volume(), missing, low]);
        assert_eq!(
            storage_line(&Input {
                storage: &storage,
                ..input
            }),
            "Storage · Builds below floor"
        );
    }

    #[test]
    fn a_checking_vm_never_offers_wake_in_the_menu() {
        let entries = plan_for(
            &[machine_with_kind("macos-vm", "vm", None, false, None)],
            None,
            "",
        );
        assert_eq!(labels(&entries)[1], "Machines · Checking…");
        assert_eq!(machine_ids(&entries), ["header:macos-vm"]);
    }

    #[test]
    fn a_service_deadline_changes_the_line_as_the_clock_advances() {
        let work = WorkMenuState::Ready {
            active_runs: 1,
            running_services: 2,
            active_containers: 1,
            lease_deadlines_ms: vec![NOW + 360_000],
            partial_error: None,
        };
        assert_eq!(work_line(&work, NOW), "Work · 2 services · 1 run · 1 lease");
        assert_eq!(work_line(&work, NOW + 60_000), "Work · 1 lease expiring");
        assert_eq!(work_line(&work, NOW + 360_000), "Work · 1 lease expired");
    }

    #[test]
    fn a_failed_network_probe_is_distinct_from_a_stopped_gateway() {
        assert_eq!(
            network_line(
                &NetworkSummary::Unavailable("timed out".into()),
                Some("Partial install")
            ),
            "Network · Gateway status unavailable"
        );
        let up = NetworkSummary::Up {
            hosted_by_barge: true,
            routes: 3,
        };
        assert_eq!(
            network_line(&up, Some("Partial install")),
            "Network · Partial install · 3 routes"
        );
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
