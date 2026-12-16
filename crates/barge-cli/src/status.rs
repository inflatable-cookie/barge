//! Read-only, bounded overview of the account and its machines.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use barge::{Barge, MaintainRun, Result, SkillCheck, SkillState, StragglerMode};
use barge_machine::{MachineLink, PowerState, Registry, ServicePhase, State};
use serde_json::{json, Value};

use crate::args::{expect_no_positionals, Options};
use crate::human::{
    age_text, area_line, describe_state, elapsed_text, format_size, now_unix_ms, volume_line,
};
use crate::output::{
    document, documented_maintain_run, documented_scratch_defaults, documented_status,
};
use crate::scratch::format_defaults_line;
use crate::storage_usage;

const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

pub(crate) fn status(arguments: &[String], json_output: bool) -> Result<()> {
    let options = Options::parse(arguments, &[], &["storage"])?;
    expect_no_positionals(&options)?;
    let barge = Barge::open_read_only()?;
    let volumes = barge.status()?;
    let usage = barge.usage();
    let now = now_unix_ms();
    if options.flag("storage") && !json_output {
        for volume in &volumes {
            println!("{}", volume_line(volume));
            println!(
                "  {}",
                storage_usage::status_line(&usage, &volume.spec, now)
            );
            for area in &volume.areas {
                println!("  {}", area_line(area));
            }
        }
        print_usage_error(&usage);
        return Ok(());
    }

    let (machines, services, probes_complete) = observe_machines();
    let runs = barge.machine_status();
    let containers = barge.container_status();
    let (run_leases, run_error) = match runs {
        Ok(status) => (
            Some(
                status
                    .leases
                    .into_iter()
                    .filter(|lease| lease.ended.is_none())
                    .collect::<Vec<_>>(),
            ),
            None,
        ),
        Err(error) => (None, Some(error.to_string())),
    };
    let (container_leases, container_error) = match containers {
        Ok(leases) => (
            Some(
                leases
                    .into_iter()
                    .filter(|lease| lease.ended.is_none())
                    .collect::<Vec<_>>(),
            ),
            None,
        ),
        Err(error) => (None, Some(error.to_string())),
    };
    let maintain = barge.last_maintain();
    let scheduled_budget_s = barge
        .maintain_config()
        .ok()
        .and_then(|config| config.budget_s)
        .filter(|budget_s| *budget_s != barge::DEFAULT_MAINTAIN_BUDGET.as_secs());
    let running_since = barge
        .maintain_state()
        .map(|state| state.and_then(|state| state.running_since_unix_ms))
        .unwrap_or(None);
    let maintain_locked = barge.maintain_locked().unwrap_or(false);
    let scratch_defaults = barge.scratch_defaults();
    let skill = barge.skill_check();
    let network = observe_network();
    let work = json!({"run_leases": run_leases, "run_error": run_error, "container_leases": container_leases, "container_error": container_error, "services": services, "services_complete": probes_complete});
    if json_output {
        let housekeeping = match maintain {
            Ok(last_run) => json!({
                "last_run": last_run.map(documented_maintain_run),
                "error": null,
                "scheduled_budget_s": scheduled_budget_s,
            }),
            Err(error) => json!({
                "last_run": null,
                "error": error.to_string(),
                "scheduled_budget_s": scheduled_budget_s,
            }),
        };
        let defaults_json = match scratch_defaults {
            Ok(defaults) => documented_scratch_defaults(defaults),
            Err(_) => Value::Null,
        };
        let skill_state_json = skill
            .as_ref()
            .ok()
            .map(|check| json!(check.state.as_str()))
            .unwrap_or(Value::Null);
        let storage_usage =
            storage_usage::status_json(&usage, volumes.iter().map(|volume| &volume.spec), now);
        return document(
            "barge.status/1",
            vec![
                (
                    "volumes",
                    json!(volumes
                        .into_iter()
                        .map(documented_status)
                        .collect::<Vec<_>>()),
                ),
                ("usage", storage_usage),
                ("housekeeping", housekeeping),
                ("scratch_defaults", defaults_json),
                ("skill_state", skill_state_json),
                ("machines", machines),
                ("work", work),
                ("network", network),
            ],
        );
    }
    println!("Storage");
    if volumes.is_empty() {
        println!("  no volumes registered");
    }
    for volume in &volumes {
        let space = volume.free_bytes.map_or_else(String::new, |free| {
            format!(
                ", free {} (reserve {}, floor {})",
                format_size(free),
                format_size(volume.spec.reserve_bytes),
                format_size(volume.spec.floor_bytes)
            )
        });
        println!(
            "  {}{}: {}{}",
            volume.spec.name,
            if volume.spec.ram.is_some() {
                " (RAM)"
            } else {
                ""
            },
            describe_state(&volume.state),
            space
        );
        println!(
            "  {}",
            storage_usage::status_line(&usage, &volume.spec, now)
        );
    }
    print_usage_error(&usage);
    if !volumes.iter().any(|v| v.spec.ram.is_some()) {
        println!("  RAM: not configured");
    }
    println!(
        "{}",
        housekeeping_line(
            now_unix_ms(),
            &maintain,
            running_since,
            maintain_locked,
            scheduled_budget_s,
        )
    );
    if let Some(line) = straggler_line(&maintain) {
        println!("{line}");
    }
    println!(
        "  {}",
        match &scratch_defaults {
            Ok(defaults) => {
                let line = format_defaults_line(defaults.as_ref());
                line.replacen("scratch defaults:", "Scratch defaults:", 1)
            }
            Err(error) => format!("Scratch defaults: unavailable ({error})"),
        }
    );
    if let Some(line) = skill_line(&skill) {
        println!("{line}");
    }
    println!("  Doctor: run barge doctor");
    println!("  Details: barge volume list");
    println!("Machines");
    if let Some(error) = machines["error"].as_str() {
        println!("  unavailable: {error}");
    }
    if let Some(entries) = machines["entries"].as_array() {
        if entries.is_empty() && machines["error"].is_null() {
            println!("  no machines registered");
        }
        for entry in entries {
            let pending = &entry["pending"];
            let countdown = pending["deadline_unix_ms"]
                .as_u64()
                .map(|deadline| {
                    format!(
                        " {} {}",
                        pending["action"].as_str().unwrap_or("action"),
                        crate::human::until_text(crate::human::now_unix_ms(), deadline)
                    )
                })
                .unwrap_or_default();
            println!(
                "  {}: {}{}",
                entry["name"].as_str().unwrap_or("?"),
                entry["state"].as_str().unwrap_or("unknown"),
                countdown
            );
        }
    }
    println!("  Details: barge machine list; barge machine status <name>");
    println!("Work");
    print_list(
        "run leases",
        &work["run_leases"],
        &work["run_error"],
        "repo",
    );
    print_list(
        "container leases",
        &work["container_leases"],
        &work["container_error"],
        "id",
    );
    print_list("services", &work["services"], &Value::Null, "id");
    if !probes_complete {
        println!("  services incomplete: some machines could not be observed");
    }
    println!("  Details: barge run status; barge container status; barge service list <machine>");
    println!("Network");
    println!(
        "  gateway: {}",
        network["gateway"].as_str().unwrap_or("unknown")
    );
    if let Some(count) = network["route_count"].as_u64() {
        println!("  {count} routes");
    }
    if let Some(error) = network["error"].as_str() {
        println!("  {error}");
    }
    print_list(
        "service forwards (gateway routes)",
        &network["service_forwards"],
        &Value::Null,
        "name",
    );
    println!("  Details: barge gateway status; barge gateway routes");
    Ok(())
}

fn print_usage_error(usage: &Result<Option<barge::UsageCache>>) {
    if let Err(error) = usage {
        println!("  Usage cache unavailable ({error})");
    }
}

fn housekeeping_line(
    now_ms: u64,
    maintain: &Result<Option<MaintainRun>>,
    running_since: Option<u64>,
    locked: bool,
    scheduled_budget_s: Option<u64>,
) -> String {
    let budget_prefix = scheduled_budget_s.map_or_else(String::new, |budget_s| {
        format!("scheduled budget {}, ", budget_text(budget_s))
    });
    if locked {
        return match running_since {
            Some(started) => format!(
                "  Housekeeping: {budget_prefix}running for {}",
                elapsed_text(now_ms.saturating_sub(started))
            ),
            None => format!("  Housekeeping: {budget_prefix}running"),
        };
    }
    if let Some(started) = running_since {
        return format!(
            "  Housekeeping: {budget_prefix}last run incomplete (interrupted {})",
            age_text(now_ms, started)
        );
    }
    match maintain {
        Ok(None) => format!("  Housekeeping: {budget_prefix}not yet run"),
        Ok(Some(run)) => {
            let age = age_text(now_ms, run.finished_unix_ms);
            let size = format_size(run.reclaimed_bytes);
            let noun = if run.reclaimed_entries == 1 {
                "entry"
            } else {
                "entries"
            };
            if run.budget_exceeded {
                return format!(
                    "  Housekeeping: {budget_prefix}last run incomplete (budget), reclaimed {size} in {} {noun}{}",
                    run.reclaimed_entries,
                    usage_note(run),
                );
            }
            if let Some(error) = &run.error {
                format!(
                    "  Housekeeping: {budget_prefix}failed {age} ({error}); reclaimed {size} in {} {noun}{}",
                    run.reclaimed_entries,
                    usage_note(run),
                )
            } else if run.complete {
                format!(
                    "  Housekeeping: {budget_prefix}{age}, reclaimed {size} in {} {noun}{}",
                    run.reclaimed_entries,
                    usage_note(run),
                )
            } else {
                format!(
                    "  Housekeeping: {budget_prefix}{age}, reclaimed {size} in {} {noun} (paused at time limit){}",
                    run.reclaimed_entries,
                    usage_note(run),
                )
            }
        }
        Err(error) => format!("  Housekeeping: unavailable ({error})"),
    }
}

fn usage_note(run: &MaintainRun) -> String {
    if run.usage_skipped {
        " (usage skipped)".to_string()
    } else if let Some(duration_ms) = run.usage_duration_ms {
        format!(" (usage {}s)", duration_ms / 1_000)
    } else {
        String::new()
    }
}

fn budget_text(budget_s: u64) -> String {
    if budget_s.is_multiple_of(60) {
        format!("{} min", budget_s / 60)
    } else {
        format!("{budget_s} s")
    }
}

fn straggler_line(maintain: &Result<Option<MaintainRun>>) -> Option<String> {
    let Ok(Some(run)) = maintain else {
        return None;
    };
    if run.straggler_scan_incomplete && run.straggler_count.is_none() {
        return Some("  Stragglers: scan incomplete (paused)".to_string());
    }
    let count = run.straggler_count?;
    let bytes = run.straggler_bytes.unwrap_or(0);
    let size = if run.straggler_bytes_approximate {
        format!("at least {}", format_size(bytes))
    } else {
        format_size(bytes)
    };
    let noun = if count == 1 {
        "straggler"
    } else {
        "stragglers"
    };
    let mode = match run.straggler_mode {
        Some(StragglerMode::Report) if count > 0 => " (report-only)",
        _ => "",
    };
    let pending = match run.straggler_pending_count {
        0 => String::new(),
        1 => ", 1 unfinished walk".to_string(),
        pending => format!(", {pending} unfinished walks"),
    };
    if run.straggler_scan_incomplete {
        let cause = if run.error.is_some() {
            "interrupted"
        } else {
            "paused"
        };
        return Some(format!(
            "  Stragglers: scan incomplete ({cause}); {count} {noun} found so far ({size}{pending}){mode}"
        ));
    }
    Some(format!(
        "  Stragglers: {count} {noun} ({size}{pending}){mode}"
    ))
}

fn skill_line(skill: &Result<SkillCheck>) -> Option<String> {
    let check = skill.as_ref().ok()?;
    match check.state {
        SkillState::Current => None,
        SkillState::Missing => Some("  Skill: missing (run barge skill install)".to_string()),
        SkillState::Stale => {
            Some("  Skill: stale (run barge skill install or barge maintain)".to_string())
        }
        SkillState::Foreign => Some(format!(
            "  Skill: unmanaged at {}",
            check.skill_dir.display()
        )),
    }
}

fn print_list(label: &str, values: &Value, error: &Value, field: &str) {
    if let Some(error) = error.as_str() {
        println!("  {label}: unavailable ({error})");
        return;
    }
    let Some(values) = values.as_array() else {
        println!("  {label}: unavailable");
        return;
    };
    let names = values
        .iter()
        .take(3)
        .filter_map(|value| value[field].as_str())
        .collect::<Vec<_>>();
    let suffix = if names.is_empty() {
        String::new()
    } else {
        format!(" ({})", names.join(", "))
    };
    println!("  {} {label}{suffix}", values.len());
}

fn observe_machines() -> (Value, Vec<Value>, bool) {
    let registry = match Registry::discover() {
        Ok(registry) => registry,
        Err(error) => {
            return (
                json!({"entries": [], "error": error.to_string()}),
                vec![],
                false,
            )
        }
    };
    let machines = match registry.list() {
        Ok(machines) => machines,
        Err(error) => {
            return (
                json!({"entries": [], "error": error.to_string()}),
                vec![],
                false,
            )
        }
    };
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let (sender, receiver) = mpsc::channel();
    let mut entries: Vec<Value> = machines
        .iter()
        .map(|machine| json!({"name": machine.name(), "state": "unreachable", "pending": null}))
        .collect();
    for (index, machine) in machines.into_iter().enumerate() {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let result = Registry::discover()
                .and_then(|registry| registry.credentials(machine.name()))
                .and_then(|credentials| {
                    MachineLink::for_machine(&machine, credentials)
                        .run(|client| client.state_with_runs_and_power())
                        .map(|result| result.value)
                });
            let _ = sender.send((index, result));
        });
    }
    drop(sender);
    let mut services = Vec::new();
    let mut complete = true;
    let mut received = 0;
    while received < entries.len() {
        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((index, Ok(state))) => {
                received += 1;
                let name = entries[index]["name"].as_str().unwrap_or("").to_owned();
                entries[index] = machine_entry(&name, &state);
                if state.max_services.is_none() {
                    complete = false;
                }
                services.extend(state.services.into_iter().filter(|service| service.phase != ServicePhase::Finished).map(|service| json!({"machine": name, "id": service.id, "name": service.name, "phase": service.phase, "active_tunnels": service.active_tunnels})));
            }
            Ok((_index, Err(_))) => {
                received += 1;
                complete = false;
            }
            Err(_) => {
                complete = false;
                break;
            }
        }
    }
    (
        json!({"entries": entries, "error": null}),
        services,
        complete,
    )
}

fn machine_entry(name: &str, state: &State) -> Value {
    let label = if state.pending.is_some() {
        "pending"
    } else {
        match state.power {
            PowerState::Awake => "awake",
            PowerState::Asleep => "asleep",
            PowerState::Unknown => "unknown",
        }
    };
    json!({"name": name, "state": label, "pending": state.pending})
}

fn observe_network() -> Value {
    let paths = match barge_gateway::Paths::production() {
        Ok(paths) => paths,
        Err(error) => {
            return json!({"gateway": "unknown", "route_count": null, "service_forwards": null, "error": error.to_string()})
        }
    };
    observe_network_at(&paths.control)
}

fn observe_network_at(control: &std::path::Path) -> Value {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return json!({"gateway": "unknown", "route_count": null, "service_forwards": null, "error": error.to_string()})
        }
    };
    runtime.block_on(async {
        let result = tokio::time::timeout(PROBE_TIMEOUT, async {
            let mut client = barge_gateway::Client::connect(control).await?;
            let routes = client.list().await?;
            Ok::<_, barge_gateway::Error>(routes)
        }).await;
        match result {
            Ok(Ok(routes)) => {
                let forwards: Vec<_> = routes.iter().filter(|entry| entry.route.owner.tool == "barge").map(|entry| json!({"name": entry.route.name, "service_id": entry.route.owner.token})).collect();
                json!({"gateway": "up", "route_count": routes.len(), "service_forwards": forwards, "error": null})
            }
            Ok(Err(barge_gateway::Error::Io(error))) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => json!({"gateway": "down", "route_count": null, "service_forwards": null, "error": null}),
            Ok(Err(error)) => json!({"gateway": "unknown", "route_count": null, "service_forwards": null, "error": error.to_string()}),
            Err(_) => json!({"gateway": "unknown", "route_count": null, "service_forwards": null, "error": "gateway timed out"}),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn maintain_run(complete: bool, budget_exceeded: bool, error: Option<&str>) -> MaintainRun {
        MaintainRun {
            started_unix_ms: 1_000_000,
            finished_unix_ms: 1_001_000,
            reclaimed_bytes: 10,
            reclaimed_entries: 1,
            kept_entries: 0,
            complete,
            usage_duration_ms: None,
            usage_skipped: false,
            error: error.map(str::to_string),
            budget_exceeded,
            straggler_mode: None,
            straggler_count: None,
            straggler_bytes: None,
            straggler_bytes_approximate: false,
            straggler_pending_count: 0,
            straggler_scan_incomplete: false,
            stragglers_excluded: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn housekeeping_line_names_running_budget_and_interrupted_runs() {
        let paused = Ok(Some(maintain_run(false, false, None)));
        assert!(housekeeping_line(1_002_000, &paused, None, false, None)
            .contains("paused at time limit"));
        assert!(
            housekeeping_line(1_002_000, &paused, None, false, Some(1800))
                .contains("scheduled budget 30 min")
        );
        assert!(housekeeping_line(1_002_000, &paused, None, false, Some(90))
            .contains("scheduled budget 90 s"));

        let budgeted = Ok(Some(maintain_run(false, true, None)));
        assert_eq!(
            housekeeping_line(1_002_000, &budgeted, None, false, None),
            "  Housekeeping: last run incomplete (budget), reclaimed 10 B in 1 entry"
        );

        let mut skipped_run = maintain_run(true, false, None);
        skipped_run.usage_skipped = true;
        assert!(
            housekeeping_line(1_002_000, &Ok(Some(skipped_run)), None, false, None)
                .ends_with("(usage skipped)")
        );

        let mut measured_run = maintain_run(true, false, None);
        measured_run.usage_duration_ms = Some(2_500);
        assert!(
            housekeeping_line(1_002_000, &Ok(Some(measured_run)), None, false, None)
                .ends_with("(usage 2s)")
        );

        let failed = Ok(Some(maintain_run(
            false,
            false,
            Some("cannot inspect straggler /tmp/leftover: exceeds max depth"),
        )));
        let failed_line = housekeeping_line(1_002_000, &failed, None, false, None);
        assert!(failed_line.contains("failed"));
        assert!(
            failed_line.contains("cannot inspect straggler /tmp/leftover: exceeds max depth"),
            "status must show the recorded inspection reason: {failed_line}"
        );

        assert_eq!(
            housekeeping_line(2_000_000, &paused, Some(1_000_000), true, None),
            "  Housekeeping: running for 16 min"
        );
        assert_eq!(
            housekeeping_line(2_000_000, &paused, None, true, None),
            "  Housekeeping: running"
        );
        assert!(
            housekeeping_line(2_000_000, &paused, Some(1_000_000), false, None)
                .contains("incomplete (interrupted")
        );
    }

    #[test]
    fn straggler_line_shows_pending_walks_and_lower_bound_bytes() {
        let mut run = maintain_run(false, false, None);
        run.straggler_count = Some(1);
        run.straggler_bytes = Some(512);
        run.straggler_bytes_approximate = true;
        run.straggler_pending_count = 1;

        assert_eq!(
            straggler_line(&Ok(Some(run))).as_deref(),
            Some("  Stragglers: 1 straggler (at least 512 B, 1 unfinished walk)")
        );
    }

    #[test]
    fn straggler_line_names_an_incomplete_scan() {
        let mut paused = maintain_run(false, false, None);
        paused.straggler_count = Some(0);
        paused.straggler_bytes = Some(0);
        paused.straggler_scan_incomplete = true;
        assert_eq!(
            straggler_line(&Ok(Some(paused))).as_deref(),
            Some("  Stragglers: scan incomplete (paused); 0 stragglers found so far (0 B)")
        );

        let mut partial = maintain_run(false, false, None);
        partial.straggler_count = Some(2);
        partial.straggler_bytes = Some(2048);
        partial.straggler_bytes_approximate = true;
        partial.straggler_mode = Some(StragglerMode::Report);
        partial.straggler_scan_incomplete = true;
        assert_eq!(
            straggler_line(&Ok(Some(partial))).as_deref(),
            Some(
                "  Stragglers: scan incomplete (paused); 2 stragglers found so far (at least 2.0 KiB) (report-only)"
            )
        );

        let mut failed = maintain_run(false, false, Some("boom"));
        failed.straggler_count = Some(1);
        failed.straggler_bytes = Some(512);
        failed.straggler_scan_incomplete = true;
        assert_eq!(
            straggler_line(&Ok(Some(failed))).as_deref(),
            Some("  Stragglers: scan incomplete (interrupted); 1 straggler found so far (512 B)")
        );

        let mut stopped = maintain_run(false, true, None);
        stopped.straggler_scan_incomplete = true;
        assert_eq!(
            straggler_line(&Ok(Some(stopped))).as_deref(),
            Some("  Stragglers: scan incomplete (paused)")
        );
    }

    #[test]
    fn absent_gateway_is_down_with_unknown_routes() {
        let fixture = barge::testing::TempDir::new("status-gateway").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(fixture.child("."), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let network = observe_network_at(&fixture.child("missing.sock"));
        assert_eq!(network["gateway"], "down");
        assert!(network["route_count"].is_null());
        assert!(network["service_forwards"].is_null());
    }
}
