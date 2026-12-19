use std::io::Write;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use barge::{Barge, Error, ErrorKind, Result};
use barge_machine::{
    backfill, follow_addresses, local_hostname, match_registered_with, pair_time_left,
    remember_path, sanitize_machine_name, AssumeYes, Confirmation, DaemonClient, DatagramSender,
    DiscoveredMachine, Machine, MachineLink, MatchProbe, MdnsBrowser, NetworkProbe, PairStatus,
    Path, PowerActionKind, PowerState, Registry, State, UdpMdnsBrowser, UdpSender, WakeResult,
    DEFAULT_DISCOVER_TIMEOUT, DEFAULT_POWER_DELAY_S, DEFAULT_PRESENCE_ALLOW_TTL_S,
    PRESENCE_ALLOW_TTL_S,
};
use serde_json::json;

use crate::args::{expect_no_positionals, Options};
use crate::human;
use crate::output::document;
use crate::pair_guide::{self, Countdown};

const VERBS: &str = "discover, add, set, list, remove, wake, stop, pair, unpair, clients, revoke, status, hold, release, presence, approve, deny, sleep, restart, shutdown or cancel";
const IDLE_STOP_ALIAS: (&str, &str) = ("idle-stop-s", "idle-stop");
const PAIR_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Outlasts the request, so the daemon's `expired` answer is what ends a wait.
const DEFAULT_PAIR_TIMEOUT: Duration = Duration::from_millis(barge_machine::PAIR_TTL_MS + 5_000);

/// Where a machine verb reaches the outside world: the registry, Wake-on-LAN
/// sender, and mDNS browser. Tests replace each one.
pub(crate) struct Env<'a, S, B> {
    pub(crate) discover: &'a dyn Fn() -> Result<Registry>,
    pub(crate) sender: &'a S,
    pub(crate) browser: &'a B,
    pub(crate) probe: &'a dyn MatchProbe,
    pub(crate) pair_poll_interval: Duration,
}

pub(crate) fn machine(arguments: &[String], json: bool) -> Result<()> {
    let discover = || Registry::discover().map_err(machine_error);
    machine_dispatch(
        arguments,
        json,
        &Env {
            discover: &discover,
            sender: &UdpSender,
            browser: &UdpMdnsBrowser,
            probe: &NetworkProbe,
            pair_poll_interval: PAIR_POLL_INTERVAL,
        },
    )
}

/// Answers nothing: the tests never reach the network.
#[cfg(test)]
struct SilentProbe;

#[cfg(test)]
impl MatchProbe for SilentProbe {
    fn mac(&self, _found: &DiscoveredMachine) -> Option<String> {
        None
    }

    fn resolve(&self, _hostname: &str) -> Vec<std::net::IpAddr> {
        Vec::new()
    }
}

#[cfg(test)]
pub(crate) fn machine_with<S: DatagramSender, B: MdnsBrowser>(
    arguments: &[String],
    json: bool,
    registry: &Registry,
    sender: &S,
    browser: &B,
) -> Result<()> {
    let discover = || Ok(registry.clone());
    machine_dispatch(
        arguments,
        json,
        &Env {
            discover: &discover,
            sender,
            browser,
            probe: &SilentProbe,
            pair_poll_interval: Duration::from_millis(10),
        },
    )
}

fn machine_dispatch<S: DatagramSender, B: MdnsBrowser>(
    arguments: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let Some(command) = arguments.first().map(String::as_str) else {
        return Err(Error::usage(format!("machine needs {VERBS}")));
    };
    let rest = &arguments[1..];
    match command {
        "discover" => discover_machines(rest, json, env),
        "add" => add(rest, json, env),
        "set" => set(rest, json, env),
        "list" => list(rest, json, env),
        "remove" => remove(rest, json, env),
        "stop" => stop(rest, json, env),
        "wake" => wake(rest, json, env),
        "pair" => pair(rest, json, env),
        "approve" | "deny" => decide_pair(command, rest, json, env),
        "unpair" => unpair(rest, json, env),
        "clients" => clients(rest, json, env),
        "revoke" => revoke(rest, json, env),
        "status" => status(rest, json, env),
        "presence" => presence(rest, json, env),
        "hold" | "release" => operator_hold(command, rest, json, env),
        "sleep" => machine_power(PowerActionKind::Sleep, rest, json, env),
        "restart" => machine_power(PowerActionKind::Restart, rest, json, env),
        "shutdown" => machine_power(PowerActionKind::Shutdown, rest, json, env),
        "cancel" => cancel(rest, json, env),
        other => Err(Error::usage(format!(
            "unknown machine command {other:?}; use {VERBS}"
        ))),
    }
}

fn stop<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine stop", "name")?;
    let machine = find_machine(&(env.discover)()?, &name)?;
    barge_machine::stop_configured(&machine).map_err(machine_error)?;
    if json {
        document("barge.machine-stop/1", vec![("machine_name", json!(name))])?;
    } else {
        println!("stopped machine {name}");
    }
    Ok(())
}

fn presence<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    const USAGE: &str = "machine presence needs active, allow-runs or auto";
    let (verb, args) = rest.split_first().ok_or_else(|| Error::usage(USAGE))?;
    let (options, command) = match verb.as_str() {
        "active" => {
            let options = Options::parse(args, &["for", "reason"], &[])?;
            let ttl = Duration::from_secs(presence_ttl(&options, "for", 180, 30..=900, "3m")?);
            let reason = options.get("reason").unwrap_or_default();
            (options, PresenceCommand::Active { ttl, reason })
        }
        "allow-runs" => {
            let options = Options::parse(args, &["for", "ttl"], &[])?;
            let flag = if options.get("ttl").is_some() {
                if options.get("for").is_some() {
                    return Err(Error::usage("--for was given twice"));
                }
                "ttl"
            } else {
                "for"
            };
            let ttl = presence_ttl(
                &options,
                flag,
                DEFAULT_PRESENCE_ALLOW_TTL_S,
                PRESENCE_ALLOW_TTL_S,
                "30m",
            )?;
            (options, PresenceCommand::AllowRuns(ttl))
        }
        "auto" => {
            let options = Options::parse(args, &[], &["client-only"])?;
            let command = if options.flag("client-only") {
                PresenceCommand::AutoClient
            } else {
                PresenceCommand::Auto
            };
            (options, command)
        }
        _ => return Err(Error::usage(USAGE)),
    };
    let name = options.single("machine presence", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let reached = machine_link(&registry, &machine)?
        .run(|client| match &command {
            PresenceCommand::Active { ttl, reason } => client.presence_hold(*ttl, reason),
            PresenceCommand::AutoClient => client.presence_release(),
            PresenceCommand::AllowRuns(ttl) => client.presence_allow(*ttl),
            PresenceCommand::Auto => client.presence_auto(),
        })
        .map_err(machine_error)?;
    remember_route(&registry, machine.name(), reached.path)?;
    if json {
        document(
            "barge.machine-presence/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("until_unix_ms", json!(reached.value.until_unix_ms)),
            ],
        )?;
    } else {
        let message = match command {
            PresenceCommand::Active { .. } => "marked presence active",
            PresenceCommand::AutoClient => "cleared this client's active presence",
            PresenceCommand::AllowRuns(_) => "runs allowed while active",
            PresenceCommand::Auto => "automatic presence restored",
        };
        print!("{message} on {}", machine.name());
        if let Some(until) = reached.value.until_unix_ms {
            print!(" until {} local", human::local_clock(until));
        }
        println!();
    }
    Ok(())
}

enum PresenceCommand {
    Active { ttl: Duration, reason: String },
    AutoClient,
    AllowRuns(u64),
    Auto,
}

fn presence_ttl(
    options: &Options,
    flag: &str,
    default: u64,
    range: RangeInclusive<u64>,
    example: &str,
) -> Result<u64> {
    let Some(text) = options.get(flag) else {
        return Ok(default);
    };
    crate::args::parse_duration(flag, &text)
        .ok()
        .map(|duration| duration.as_secs())
        .filter(|seconds| range.contains(seconds))
        .ok_or_else(|| {
            Error::usage(format!(
                "--{flag} must be {}-{} seconds (for example {example})",
                range.start(),
                range.end()
            ))
        })
}

fn operator_hold<S: DatagramSender, B: MdnsBrowser>(
    command: &str,
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let holding = command == "hold";
    let value_flags: &[_] = if holding { &["reason"] } else { &[] };
    let options = Options::parse(rest, value_flags, &[])?;
    let selector = options.single(&format!("machine {command}"), "name")?;
    let registry = (env.discover)()?;
    let machines = registry.list().map_err(machine_error)?;
    let registered = lookup_machine(&machines, &selector)?;
    let name = registered.map_or(selector.as_str(), Machine::name);
    let barge = Barge::open()?;
    if holding {
        let reason = options.get("reason");
        barge.machine_hold(name, reason.clone())?;
        if json {
            document(
                "barge.machine-held/1",
                vec![("machine_id", json!(selector)), ("reason", json!(reason))],
            )?;
        } else {
            println!("held new runs on {name}");
        }
    } else {
        // Older versions could write under the ID. Clear both keys in one
        // update, provided the ID still resolves to this same machine.
        let legacy_id = registered.and_then(Machine::id).filter(|id| {
            *id != name
                && matches!(lookup_machine(&machines, id), Ok(Some(found)) if found.name() == name)
        });
        if let Some(id) = legacy_id {
            barge.machine_release_many(&[name, id])?;
        } else {
            barge.machine_release(name)?;
        }
        if json {
            document(
                "barge.machine-released/1",
                vec![("machine_id", json!(selector))],
            )?;
        } else {
            println!("cleared the operator hold on {name}");
        }
    }
    Ok(())
}

pub(crate) fn find_machine(registry: &Registry, selector: &str) -> Result<Machine> {
    let machines = registry.list().map_err(machine_error)?;
    lookup_machine(&machines, selector)?
        .cloned()
        .ok_or_else(|| Error::not_found(format!("machine {selector:?} is not registered")))
}

fn lookup_machine<'a>(machines: &'a [Machine], selector: &str) -> Result<Option<&'a Machine>> {
    if let Some(machine) = machines.iter().find(|machine| machine.name() == selector) {
        return Ok(Some(machine));
    }
    let mut ids = machines
        .iter()
        .filter(|machine| machine.id() == Some(selector));
    let machine = ids.next();
    if ids.next().is_some() {
        return Err(Error::refused(format!(
            "multiple machines match ID {selector:?}; use a name"
        )));
    }
    Ok(machine)
}

fn discover_machines<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &["timeout"], &[])?;
    expect_no_positionals(&options)?;
    let timeout = parse_timeout(&options, DEFAULT_DISCOVER_TIMEOUT)?;
    let registry = (env.discover)()?;
    let found = env.browser.browse(timeout).map_err(machine_error)?;

    // Keep registered IP/port current when a paired machine's DHCP lease moves.
    let _ = follow_addresses(&registry, &found);
    let registered = registry.list().map_err(machine_error)?;
    let matches: Vec<Option<&Machine>> = found
        .iter()
        .map(|item| match_registered_with(item, &registered, env.probe))
        .collect();

    let entries: Vec<serde_json::Value> = found
        .iter()
        .zip(&matches)
        .map(|(item, matched)| {
            json!({
                "id": item.id,
                "name": item.name,
                "mode": item.mode,
                "protocol_version": item.protocol_version,
                "address": item.address,
                "port": item.port,
                "registered_as": matched.map(Machine::name),
            })
        })
        .collect();

    if json {
        document(
            "barge.machine-discover/1",
            vec![("discovered", serde_json::Value::Array(entries))],
        )?;
    } else if found.is_empty() {
        println!("no machines found");
    } else {
        for (item, matched) in found.iter().zip(&matches) {
            let status = match matched {
                Some(m) => format!("registered as {}", m.name()),
                None => "not registered".to_string(),
            };
            println!(
                "{} ({}) at {}:{} [{}] — {}",
                item.name, item.id, item.address, item.port, item.mode, status
            );
        }
    }
    Ok(())
}

fn add<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse_with_aliases(
        rest,
        &[
            "name",
            "hostname",
            "tailscale-name",
            "mac",
            "broadcast",
            "port",
            "daemon-port",
            "id",
            "timeout",
            "wake-command",
            "wake-timeout",
            "stop-command",
            "idle-stop",
        ],
        &[],
        &[IDLE_STOP_ALIAS],
    )?;
    let manual = options.get("hostname").is_some()
        || options.get("mac").is_some()
        || options.get("tailscale-name").is_some()
        || options.get("broadcast").is_some()
        || options.get("port").is_some()
        || options.get("daemon-port").is_some()
        || options.get("wake-command").is_some();

    let mut machine = if manual {
        expect_no_positionals(&options)?;
        if options.get("id").is_some() || options.get("timeout").is_some() {
            return Err(Error::usage(
                "--id and --timeout cannot be combined with manual --hostname/--mac/--wake-command flags",
            ));
        }
        machine_from_options(&options)?
    } else if let Some(target) = discovery_target(&options)? {
        let timeout = parse_timeout(&options, DEFAULT_DISCOVER_TIMEOUT)?;
        let found = env.browser.browse(timeout).map_err(machine_error)?;
        let chosen = select_discovered(&found, &target)?;
        let local_name = options
            .get("name")
            .unwrap_or_else(|| sanitize_machine_name(&chosen.name));
        Machine::discovered(
            chosen.id.clone(),
            local_name,
            chosen.address.clone(),
            chosen.port,
        )
        .map_err(machine_error)?
    } else {
        // Preserves the existing required-flag usage error when `machine add`
        // is invoked with no arguments.
        machine_from_options(&options)?
    };

    if let Some(duration) = options.duration("wake-timeout")? {
        machine = machine
            .with_wake_timeout_s(Some(duration.as_secs()))
            .map_err(machine_error)?;
    }

    if let Some(value) = options.get("stop-command") {
        let argv = serde_json::from_str(&value).map_err(|e| {
            Error::usage(format!("--stop-command must be a JSON string array: {e}"))
        })?;
        machine = machine
            .with_stop_command(Some(argv))
            .map_err(machine_error)?;
    }
    if let Some(duration) = options.duration("idle-stop")? {
        machine = machine
            .with_idle_stop_s(Some(duration.as_secs()))
            .map_err(machine_error)?;
    }

    let registry = (env.discover)()?;
    registry.add(machine.clone()).map_err(machine_error)?;
    if json {
        document("barge.machine/1", vec![("machine", json!(machine))])?;
    } else {
        println!("added machine {} ({})", machine.name(), machine.hostname());
    }
    Ok(())
}

fn discovery_target(options: &Options) -> Result<Option<String>> {
    match (options.get("id"), options.positionals.as_slice()) {
        (Some(_), [_, ..]) => Err(Error::usage(
            "machine add takes either <id-or-name> or --id, not both",
        )),
        (Some(id), []) => Ok(Some(id)),
        (None, [target]) => Ok(Some(target.clone())),
        (None, []) => Ok(None),
        (None, _) => Err(Error::usage(
            "machine add takes at most one <id-or-name> positional argument",
        )),
    }
}

fn select_discovered<'a>(
    found: &'a [DiscoveredMachine],
    target: &str,
) -> Result<&'a DiscoveredMachine> {
    if let Some(exact_id) = found.iter().find(|item| item.id == target) {
        return Ok(exact_id);
    }
    let matches: Vec<&DiscoveredMachine> = found
        .iter()
        .filter(|item| item.name.eq_ignore_ascii_case(target))
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(Error::not_found(format!(
            "no discovered machine matches {target:?}"
        ))),
        _ => Err(Error::refused(format!(
            "multiple discovered machines match {target:?}; pass the machine ID"
        ))),
    }
}

/// Record what a registered machine reported where its record lacks it. A
/// different machine ID is logged and the record is left alone.
fn record_reported(registry: &Registry, name: &str, state: &State) {
    if let Ok(outcome) = backfill(registry, name, state) {
        if let Some(reported) = outcome.id_mismatch {
            eprintln!(
                "barge: {name} reports machine ID {reported}, not the ID it is registered with; the record is unchanged"
            );
        }
    }
}

fn machine_from_options(options: &Options) -> Result<Machine> {
    let name = options.required("name")?;
    let hostname = options.required("hostname")?;
    let mut machine = match options.get("mac") {
        Some(mac) => Machine::new(name, hostname, &mac).map_err(machine_error)?,
        None if options.get("wake-command").is_some() => {
            Machine::new_without_mac(name, hostname).map_err(machine_error)?
        }
        None => {
            return Err(Error::usage(
                "--mac is required unless --wake-command is set",
            ))
        }
    };
    if let Some(name) = options.get("tailscale-name") {
        machine = machine.with_tailscale_name(Some(name));
    }
    if let Some(address) = options.get("broadcast") {
        machine = machine.with_broadcast(
            address
                .parse()
                .map_err(|_| Error::usage("--broadcast must be an IPv4 address"))?,
        );
    }
    if let Some(port) = options.get("port") {
        let port = port
            .parse::<u16>()
            .map_err(|_| Error::usage("--port must be between 1 and 65535"))?;
        machine = machine.with_port(port).map_err(machine_error)?;
    }
    if let Some(port) = options.get("daemon-port") {
        let port = port
            .parse::<u16>()
            .map_err(|_| Error::usage("--daemon-port must be between 1 and 65535"))?;
        machine = machine.with_daemon_port(port).map_err(machine_error)?;
    }
    if let Some(argv) = options.get("wake-command") {
        let argv: Vec<String> = serde_json::from_str(&argv).map_err(|error| {
            Error::usage(format!(
                "--wake-command must be a JSON string array: {error}"
            ))
        })?;
        machine = machine
            .with_wake_command(Some(argv))
            .map_err(machine_error)?;
    }
    Ok(machine)
}

fn list<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    expect_no_positionals(&options)?;
    let registry = (env.discover)()?;
    let machines = registry.list().map_err(machine_error)?;
    if json {
        document("barge.machine-list/1", vec![("machines", json!(machines))])?;
    } else if machines.is_empty() {
        println!("no machines registered");
    } else {
        for machine in machines {
            println!(
                "{}: {} ({})",
                machine.name(),
                machine.hostname(),
                machine
                    .mac()
                    .unwrap_or(if machine.wake_command().is_some() {
                        "wake command"
                    } else {
                        "unpaired"
                    })
            );
        }
    }
    Ok(())
}

fn set<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse_with_aliases(
        rest,
        &[
            "hostname",
            "mac",
            "tailscale-name",
            "wake-command",
            "wake-timeout",
            "stop-command",
            "idle-stop",
        ],
        &[
            "clear-wake-command",
            "clear-wake-timeout",
            "clear-stop-command",
            "clear-idle-stop",
        ],
        &[
            IDLE_STOP_ALIAS,
            ("no-wake-command", "clear-wake-command"),
            ("no-wake-timeout", "clear-wake-timeout"),
        ],
    )?;
    let name = options.single("machine set", "name")?;
    let has_field = [
        "hostname",
        "mac",
        "tailscale-name",
        "wake-command",
        "wake-timeout",
        "stop-command",
        "idle-stop",
    ]
    .iter()
    .any(|field| options.get(field).is_some())
        || options.flag("clear-wake-command")
        || options.flag("clear-wake-timeout")
        || options.flag("clear-stop-command")
        || options.flag("clear-idle-stop");
    if !has_field {
        return Err(Error::usage(
            "machine set needs at least one field to change",
        ));
    }
    if options.get("wake-command").is_some() && options.flag("clear-wake-command") {
        return Err(Error::usage(
            "--wake-command and --clear-wake-command cannot be combined",
        ));
    }
    if options.get("wake-timeout").is_some() && options.flag("clear-wake-timeout") {
        return Err(Error::usage(
            "--wake-timeout and --clear-wake-timeout cannot be combined",
        ));
    }
    let wake_command = options
        .get("wake-command")
        .map(|value| {
            serde_json::from_str::<Vec<String>>(&value).map_err(|error| {
                Error::usage(format!(
                    "--wake-command must be a JSON string array: {error}"
                ))
            })
        })
        .transpose()?;
    if options.get("stop-command").is_some() && options.flag("clear-stop-command")
        || options.get("idle-stop").is_some() && options.flag("clear-idle-stop")
    {
        return Err(Error::usage("cannot set and clear the same field"));
    }
    let stop_command = options
        .get("stop-command")
        .map(|value| {
            serde_json::from_str::<Vec<String>>(&value).map_err(|e| {
                Error::usage(format!("--stop-command must be a JSON string array: {e}"))
            })
        })
        .transpose()?;
    let idle_stop = options.duration("idle-stop")?.map(|value| value.as_secs());
    let clear_stop = options.flag("clear-stop-command");
    let clear_idle = options.flag("clear-idle-stop");
    let hostname = options.get("hostname");
    let mac = options.get("mac");
    let tailscale_name = options.get("tailscale-name");
    let clear_wake_command = options.flag("clear-wake-command");
    let clear_wake_timeout = options.flag("clear-wake-timeout");
    let wake_timeout_s = options
        .duration("wake-timeout")?
        .map(|value| value.as_secs());

    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let updated = registry
        .update(machine.name(), |machine| {
            // The fluent Machine setters consume their record; stage one copy
            // and publish it to the registry only after validation succeeds.
            let mut edited = machine.clone();
            if let Some(hostname) = hostname {
                edited = edited.with_hostname(hostname)?;
            }
            if let Some(mac) = mac {
                edited = edited.with_mac(&mac)?;
            }
            if let Some(tailscale_name) = tailscale_name {
                edited = edited.with_tailscale_name(Some(tailscale_name));
            }
            if let Some(wake_command) = wake_command {
                edited = edited.with_wake_command(Some(wake_command))?;
            } else if clear_wake_command {
                edited = edited.with_wake_command(None)?;
            }
            if let Some(seconds) = wake_timeout_s {
                edited = edited.with_wake_timeout_s(Some(seconds))?;
            } else if clear_wake_timeout {
                edited = edited.with_wake_timeout_s(None)?;
            }
            if let Some(argv) = stop_command {
                edited = edited.with_stop_command(Some(argv))?;
            } else if clear_stop {
                edited = edited.with_stop_command(None)?;
            }
            if let Some(seconds) = idle_stop {
                edited = edited.with_idle_stop_s(Some(seconds))?;
            } else if clear_idle {
                edited = edited.with_idle_stop_s(None)?;
            }
            if edited.mac().is_none() && edited.wake_command().is_none() {
                return Err(barge_machine::Error::usage(
                    "machine needs a MAC or a wake command",
                ));
            }
            *machine = edited;
            Ok(())
        })
        .map_err(machine_error)?;
    if json {
        document("barge.machine/1", vec![("machine", json!(updated))])?;
    } else {
        println!("updated machine {}", updated.name());
    }
    Ok(())
}

fn remove<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine remove", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let removed = registry.remove(machine.name()).map_err(machine_error)?;
    if json {
        document("barge.machine-removed/1", vec![("removed", json!(removed))])?;
    } else {
        println!("removed machine {}", removed.name());
    }
    Ok(())
}

fn wake<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine wake", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let outcome = barge_machine::wake_configured(&machine, env.sender).map_err(machine_error)?;
    let (method, destination, bytes_sent) = match outcome {
        WakeResult::MagicPacket {
            destination,
            bytes_sent,
        } => (
            "wake_on_lan",
            Some(destination.to_string()),
            Some(bytes_sent),
        ),
        WakeResult::Command => ("command", None, None),
    };
    if json {
        document(
            "barge.machine-wake/2",
            vec![
                ("machine_name", json!(machine.name())),
                ("method", json!(method)),
                ("destination", json!(destination)),
                ("bytes_sent", json!(bytes_sent)),
            ],
        )?;
    } else if method == "command" {
        println!("started configured wake command for {}", machine.name());
    } else {
        println!(
            "sent Wake-on-LAN packet for {} to {}",
            machine.name(),
            destination.unwrap_or_default()
        );
    }
    Ok(())
}

fn pair<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &["client-name", "timeout"], &[])?;
    let name = options.single("machine pair", "name")?;
    let timeout = parse_timeout(&options, DEFAULT_PAIR_TIMEOUT)?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let name = machine.name();

    let client_name = options
        .get("client-name")
        .or_else(local_hostname)
        .unwrap_or_else(|| "barge-cli".to_string());
    let unauth = DaemonClient::for_lan_unauthenticated(&machine);
    let (started, derived) = unauth.begin_pairing(&client_name).map_err(machine_error)?;

    // Stdout carries only the document under `--json`.
    let say = |line: &str| {
        if json {
            eprintln!("{line}");
        } else {
            println!("{line}");
            let _ = std::io::stdout().flush();
        }
    };
    let left = pair_time_left(started.expires_at_unix_ms, human::now_unix_ms()).min(timeout);
    say(&pair_guide::instructions(name, derived.code(), left));

    let waiting_since = Instant::now();
    let deadline = waiting_since + timeout;
    let mut countdown = Countdown::new(left);
    let client_id = loop {
        let status = unauth
            .pair_status(&started.request_id)
            .map_err(machine_error)?;
        match status.status {
            PairStatus::Pending => {
                if Instant::now() >= deadline {
                    return Err(Error::refused(pair_guide::gave_up(name)));
                }
                if let Some(line) =
                    countdown.line((waiting_since + left).saturating_duration_since(Instant::now()))
                {
                    say(&line);
                }
                std::thread::sleep(env.pair_poll_interval);
            }
            PairStatus::Approved => {
                let id = status.client_id.ok_or_else(|| {
                    Error::new(
                        ErrorKind::UnknownState,
                        "daemon approved pairing without a client_id",
                    )
                })?;
                break id;
            }
            PairStatus::Denied => {
                return Err(Error::refused(format!(
                    "pairing request for {} was denied",
                    machine.name()
                )));
            }
            PairStatus::Expired => {
                return Err(Error::refused(pair_guide::expired(name)));
            }
            PairStatus::Unknown => {
                return Err(Error::new(
                    ErrorKind::UnknownState,
                    "daemon returned an unknown pairing status",
                ));
            }
        }
    };

    let authed =
        DaemonClient::at(unauth.base()).with_client_key(&client_id, derived.key().to_vec());
    let state = authed.state().map_err(machine_error)?;
    registry
        .pair_verified(name, &client_id, derived.key(), &state, None)
        .map_err(machine_error)?;

    if json {
        document(
            "barge.machine-paired/1",
            vec![
                ("machine_name", json!(name)),
                ("client_id", json!(client_id)),
            ],
        )?;
    } else {
        println!("paired {name} (client {client_id})");
    }
    Ok(())
}

fn decide_pair<S: DatagramSender, B: MdnsBrowser>(
    verb: &str,
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let (name, request) = match options.positionals.as_slice() {
        [name] => (name, None),
        [name, request] => (name, Some(request.clone())),
        _ => {
            return Err(Error::usage(format!(
                "machine {verb} needs <name> [request]"
            )))
        }
    };
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, name)?;
    let client = approver(&registry, &machine)?;
    let request = match request {
        Some(id) => id,
        None => prompt_pair_request(&client, verb)?,
    };
    let decision = if verb == "approve" {
        client.approve_pair(&request).map_err(machine_error)?;
        "approved"
    } else {
        client.deny_pair(&request).map_err(machine_error)?;
        "denied"
    };
    if json {
        document(
            "barge.machine-pair-decision/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("request_id", json!(request)),
                ("decision", json!(decision)),
            ],
        )
    } else {
        println!("{decision} pairing request {request} on {}", machine.name());
        Ok(())
    }
}

fn prompt_pair_request(client: &DaemonClient, verb: &str) -> Result<String> {
    let pending = client.pending_pairs().map_err(machine_error)?;
    if pending.requests.is_empty() {
        return Err(Error::not_found("no pending pairing requests"));
    }
    for request in &pending.requests {
        eprintln!(
            "{}  {}  (code {})",
            request.request_id, request.client_name, request.code
        );
    }
    eprintln!("enter the request ID to {verb}, or press enter to cancel");
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|error| Error::usage(format!("cannot read pairing request selection: {error}")))?;
    let id = input.trim();
    if id.is_empty() {
        return Err(Error::refused("pairing decision cancelled"));
    }
    pending
        .requests
        .into_iter()
        .find(|request| request.request_id == id)
        .map(|request| request.request_id)
        .ok_or_else(|| Error::not_found(format!("no pending pairing request {id:?}")))
}

fn unpair<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine unpair", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let name = machine.name();
    registry.unpair(name).map_err(machine_error)?;
    if json {
        document(
            "barge.machine-unpaired/1",
            vec![("machine_name", json!(name))],
        )?;
    } else {
        println!("unpaired {name}");
    }
    Ok(())
}

fn clients<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine clients", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let client = lan_client(&registry, &machine)?;
    let list = client.clients().map_err(machine_error)?;
    if json {
        document(
            "barge.machine-clients/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("clients", json!(list.clients)),
            ],
        )?;
    } else if list.clients.is_empty() {
        println!("no paired clients on {}", machine.name());
    } else {
        for item in list.clients {
            println!(
                "{}: {} (paired {} local)",
                item.id,
                item.name,
                human::local_clock(item.paired_at_unix_ms)
            );
        }
    }
    Ok(())
}

fn revoke<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let (machine_name, client_id) = match options.positionals.as_slice() {
        [machine, client] => (machine.clone(), client.clone()),
        _ => return Err(Error::usage("machine revoke needs <name> <client-id>")),
    };
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &machine_name)?;
    let local_creds = registry
        .credentials(machine.name())
        .map_err(machine_error)?;
    let client = lan_client(&registry, &machine)?;
    let revoked = client.revoke_client(&client_id).map_err(machine_error)?;

    let revoked_self = local_creds.as_ref().is_some_and(|creds| {
        creds.client_id.as_deref() == Some(revoked.client_id.as_str())
            || (creds.client_id.is_none() && revoked.client_id == "legacy")
    });
    if revoked_self {
        let _ = registry.unpair(machine.name());
    }

    if json {
        document(
            "barge.machine-client-revoked/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("client_id", json!(revoked.client_id)),
            ],
        )?;
    } else {
        println!("revoked client {} on {}", revoked.client_id, machine.name());
    }
    Ok(())
}

fn status<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine status", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let reached = machine_link(&registry, &machine)?
        .run(|client| client.state_with_runs_and_power())
        .map_err(machine_error)?;
    let (state, mode) = (reached.value, reached.path.as_str());
    record_reported(&registry, machine.name(), &state);
    remember_route(&registry, machine.name(), reached.path)?;
    if json {
        document(
            "barge.machine-status/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("machine_state", json!(state)),
                ("mode", json!(mode)),
                ("wake_command", json!(machine.wake_command())),
                ("wake_timeout_s", json!(machine.wake_timeout_s())),
            ],
        )?;
    } else {
        let now = human::now_unix_ms();
        println!(
            "{}: {}, {} (observed {} local, {mode})",
            machine.name(),
            power_name(state.power),
            human::age_text(now, state.observed_at_unix_ms),
            human::local_clock(state.observed_at_unix_ms),
        );
        for mount in &state.run_mounts {
            println!(
                "  run mount: {} ({})",
                mount.path.display(),
                if mount.writable {
                    "writable"
                } else {
                    "read-only"
                }
            );
        }
        if let Some(pending) = state.pending {
            println!(
                "  {} pending until {} local ({})",
                pending.action.as_str(),
                human::local_clock(pending.deadline_unix_ms),
                human::until_text(now, pending.deadline_unix_ms),
            );
        }
        if let Some(deadline) = state.keep_awake_until_unix_ms {
            let local_deadline =
                now.saturating_add(deadline.saturating_sub(state.observed_at_unix_ms));
            if local_deadline > now {
                println!(
                    "  awake until {} local ({})",
                    human::local_clock(local_deadline),
                    human::until_text(now, local_deadline),
                );
            }
        }
        if let Some(load) = state.load {
            if load.presence_override {
                let expiry = load
                    .presence_override_expires_at_unix_ms
                    .map(|until| format!(" until {} local", human::local_clock(until)))
                    .unwrap_or_default();
                println!("  runs allowed while active{expiry}");
            }
            if let Some(hold) = &load.presence_hold {
                println!(
                    "  presence hold: {} ({}) until {} local",
                    hold.client,
                    hold.reason,
                    human::local_clock(hold.until_unix_ms)
                );
            }
            let mut details = Vec::new();
            if let Some(bytes) = load.mem_available_bytes {
                details.push(format!("{} available", human::format_size(bytes)));
            }
            if let Some(bytes) = load.mem_total_bytes {
                details.push(format!("{} total", human::format_size(bytes)));
            }
            if let Some(pressure) = load.mem_pressure {
                details.push(format!("{:.0}% memory pressure", pressure * 100.0));
            }
            if let Some(load_per_core) = load.load_per_core {
                details.push(format!("load/core {load_per_core:.2}"));
            }
            if let Some(user_active) = load.user_active.filter(|_| !load.presence_override) {
                let presence = load
                    .presence_source
                    .as_deref()
                    .filter(|_| load.user_active_via.as_deref() == Some("presence_file"))
                    .map(|source| format!(" (presence: {source})"))
                    .unwrap_or_default();
                details.push(if user_active {
                    format!("user active{presence}")
                } else {
                    format!("user idle{presence}")
                });
            }
            if !details.is_empty() {
                println!("  load: {}", details.join(", "));
            }
        }
    }
    Ok(())
}

fn cancel<S: DatagramSender, B: MdnsBrowser>(
    rest: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(rest, &[], &[])?;
    let name = options.single("machine cancel", "name")?;
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let reached = machine_link(&registry, &machine)?
        .run(|client| client.cancel())
        .map_err(machine_error)?;
    remember_route(&registry, machine.name(), reached.path)?;
    let result = reached.value;
    if json {
        document(
            "barge.machine-cancel/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("cancelled", json!(result.cancelled)),
            ],
        )?;
    } else if result.cancelled {
        println!("cancelled the pending action on {}", machine.name());
    } else {
        println!("nothing was pending on {}", machine.name());
    }
    Ok(())
}

/// The routes to a machine's daemon: its LAN address, then its tailnet name,
/// signed with the stored credentials. Only the route that answered is recorded.
fn machine_link(registry: &Registry, machine: &Machine) -> Result<MachineLink> {
    let credentials = registry
        .credentials(machine.name())
        .map_err(machine_error)?;
    Ok(MachineLink::for_machine(machine, credentials))
}

/// The LAN route to a machine's daemon, for the verbs the daemon serves only on
/// the LAN: pairing decisions and client management.
fn lan_client(registry: &Registry, machine: &Machine) -> Result<DaemonClient> {
    Ok(
        match registry
            .credentials(machine.name())
            .map_err(machine_error)?
        {
            Some(creds) => DaemonClient::for_lan_client(machine, creds.client_id, creds.key),
            None => DaemonClient::for_lan_unauthenticated(machine),
        },
    )
}

/// Who decides a pairing: a paired client signs, and an unpaired one on the
/// daemon's own machine uses its control socket.
fn approver(registry: &Registry, machine: &Machine) -> Result<DaemonClient> {
    #[cfg(unix)]
    if registry
        .credentials(machine.name())
        .map_err(machine_error)?
        .is_none()
    {
        return Ok(DaemonClient::for_local_approval(machine));
    }
    lan_client(registry, machine)
}

/// Remember the route that reached a machine, so it is tried first next time.
fn remember_route(registry: &Registry, name: &str, path: Path) -> Result<()> {
    remember_path(registry, name, path).map_err(machine_error)
}

/// `machine sleep|restart|shutdown <name> [--delay DUR] [--yes]`.
///
/// Sleep starts its countdown at once; restart and shutdown ask first unless
/// `--yes` was given (docs/knowledge/machines.md, "Behaviour").
fn machine_power<S: DatagramSender, B: MdnsBrowser>(
    action: PowerActionKind,
    arguments: &[String],
    json: bool,
    env: &Env<'_, S, B>,
) -> Result<()> {
    let options = Options::parse(arguments, &["delay"], &["yes"])?;
    let name = options.single(&format!("machine {}", action.as_str()), "name")?;
    let delay = match options.duration("delay")? {
        Some(duration) => {
            u32::try_from(duration.as_secs()).map_err(|_| Error::usage("--delay is too large"))?
        }
        None => DEFAULT_POWER_DELAY_S,
    };
    if json
        && !options.flag("yes")
        && matches!(action, PowerActionKind::Restart | PowerActionKind::Shutdown)
    {
        return Err(Error::usage(
            "--json requires --yes for restart or shutdown",
        ));
    }
    let registry = (env.discover)()?;
    let machine = find_machine(&registry, &name)?;
    let link = machine_link(&registry, &machine)?;
    let reached = if options.flag("yes") {
        link.request_power(machine.name(), action, delay, &AssumeYes)
    } else {
        link.request_power(machine.name(), action, delay, &Prompt)
    }
    .map_err(machine_error)?;
    remember_route(&registry, machine.name(), reached.path)?;
    let result = reached.value;
    if json {
        document(
            "barge.machine-power/1",
            vec![
                ("machine_name", json!(machine.name())),
                ("action", json!(result.action.as_str())),
                ("deadline_unix_ms", json!(result.deadline_unix_ms)),
            ],
        )?;
    } else {
        println!(
            "scheduled {} of {} for {} local (in {}s), cancellable with `barge machine cancel {}`",
            result.action.as_str(),
            machine.name(),
            human::local_clock(result.deadline_unix_ms),
            delay,
            machine.name()
        );
    }
    Ok(())
}

fn parse_timeout(options: &Options, default: Duration) -> Result<Duration> {
    let timeout = options.duration("timeout")?.unwrap_or(default);
    if timeout > Duration::from_secs(3600) {
        return Err(Error::usage("--timeout must be 0-3600 seconds"));
    }
    Ok(timeout)
}

/// The interactive confirmation: one line from stdin, anything but yes is no.
struct Prompt;

impl Confirmation for Prompt {
    fn confirm(&self, action: PowerActionKind, machine: &str, delay_s: u32) -> bool {
        eprint!("{} {} in {delay_s}s? [y/N] ", action.as_str(), machine);
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return false;
        }
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

pub(crate) fn power_name(power: PowerState) -> &'static str {
    match power {
        PowerState::Awake => "awake",
        PowerState::Asleep => "asleep",
        PowerState::Unknown => "unknown",
    }
}

pub(crate) fn machine_error(error: barge_machine::Error) -> Error {
    let kind = match error.kind() {
        barge_machine::ErrorKind::Usage => ErrorKind::Usage,
        barge_machine::ErrorKind::Refused => ErrorKind::Refused,
        barge_machine::ErrorKind::NotFound => ErrorKind::NotFound,
        barge_machine::ErrorKind::Io => ErrorKind::Io,
        barge_machine::ErrorKind::UnknownState => ErrorKind::UnknownState,
        // An absent daemon is not a state the storage library knows: the
        // message says "unreachable" and the CLI exits 3.
        barge_machine::ErrorKind::Unreachable => ErrorKind::Io,
    };
    Error::new(kind, error.message())
}

#[cfg(test)]
mod tests {
    use super::machine_with;
    use barge::testing::TempDir;
    use barge_machine::{
        auth, pairing_commitment, parse_public_key, DatagramSender, DiscoveredMachine, KeyPair,
        MdnsBrowser, PairCommit, PairResponse, PairReveal, PairRole, PairStatus,
        PairStatusResponse, Registry, PAIR_COMMIT_RESPONSE_SCHEMA,
    };
    use std::io::{self, Read, Write};

    fn read_http_request(stream: &mut impl Read) -> io::Result<Vec<u8>> {
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            request.push(byte[0]);
        }
        let headers = String::from_utf8_lossy(&request);
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let body_start = request.len();
        request.resize(body_start + length, 0);
        stream.read_exact(&mut request[body_start..])?;
        Ok(request)
    }
    use std::net::{SocketAddr, TcpListener};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Default)]
    struct FakeSender(Mutex<Vec<(Vec<u8>, SocketAddr)>>);

    impl DatagramSender for FakeSender {
        fn send_to(&self, bytes: &[u8], destination: SocketAddr) -> io::Result<usize> {
            self.0.lock().unwrap().push((bytes.to_vec(), destination));
            Ok(bytes.len())
        }
    }

    #[test]
    fn machine_wake_runs_the_configured_command_without_sending_wol() {
        let temp = TempDir::new("machine-wake-command").unwrap();
        let marker = temp.path().join("ran");
        let script = temp.path().join("wake");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let registry = Registry::open(temp.path()).unwrap();
        let sender = FakeSender::default();
        let browser = FakeBrowser(Vec::new());
        let command = serde_json::to_string(&[script.display().to_string()]).unwrap();
        machine_with(
            &arguments(&[
                "add",
                "--name",
                "vm",
                "--hostname",
                "localhost",
                "--wake-command",
                &command,
            ]),
            true,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();
        machine_with(
            &["wake".to_owned(), "vm".to_owned()],
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(marker).unwrap(), "ran");
        assert!(sender.0.lock().unwrap().is_empty(), "Wake-on-LAN was sent");
    }

    #[test]
    fn a_wake_command_that_exits_nonzero_is_a_wake_error() {
        let temp = TempDir::new("machine-wake-command-error").unwrap();
        let script = temp.path().join("wake");
        std::fs::write(&script, "#!/bin/sh\nexit 7\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let registry = Registry::open(temp.path()).unwrap();
        let machine = barge_machine::Machine::new_without_mac("vm", "localhost")
            .unwrap()
            .with_wake_command(Some(vec![script.display().to_string()]))
            .unwrap();
        registry.add(machine).unwrap();
        let sender = FakeSender::default();
        let browser = FakeBrowser(Vec::new());
        let error = machine_with(
            &arguments(&["wake", "vm"]),
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap_err();

        assert!(error.message().contains("exited with exit status: 7"));
        assert!(sender.0.lock().unwrap().is_empty(), "Wake-on-LAN was sent");
    }

    struct FakeBrowser(Vec<DiscoveredMachine>);

    impl MdnsBrowser for FakeBrowser {
        fn browse(&self, _timeout: Duration) -> barge_machine::Result<Vec<DiscoveredMachine>> {
            Ok(self.0.clone())
        }
    }

    fn arguments(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn configured_stop_can_be_set_invoked_and_cleared() {
        let temp = TempDir::new("cli-machine-stop").unwrap();
        let registry = Registry::open(temp.path()).unwrap();
        let sender = FakeSender::default();
        let browser = FakeBrowser(Vec::new());
        let run =
            |args: &[&str]| machine_with(&arguments(args), false, &registry, &sender, &browser);
        run(&[
            "add",
            "--name",
            "vm",
            "--hostname",
            "localhost",
            "--wake-command",
            r#"["true"]"#,
            "--stop-command",
            r#"["/usr/bin/true"]"#,
            "--idle-stop-s",
            "60",
        ])
        .unwrap();
        run(&["set", "vm", "--idle-stop", "1m"]).unwrap();
        assert_eq!(registry.get("vm").unwrap().idle_stop_s(), Some(60));
        run(&["set", "vm", "--idle-stop-s=2m"]).unwrap();
        assert_eq!(registry.get("vm").unwrap().idle_stop_s(), Some(120));
        assert!(run(&["set", "vm", "--idle-stop-s", "60", "--idle-stop", "2m"]).is_err());
        run(&["stop", "vm"]).unwrap();
        run(&["set", "vm", "--clear-stop-command", "--clear-idle-stop"]).unwrap();
        assert!(registry.get("vm").unwrap().stop_command().is_none());
        assert_eq!(
            run(&["stop", "vm"]).unwrap_err().kind(),
            barge::ErrorKind::Usage
        );
        assert!(run(&["set", "vm", "--idle-stop-s", "59"]).is_err());
    }

    #[test]
    fn machine_set_updates_fields_and_preserves_pairing_credentials() {
        let temp = TempDir::new("cli-machine-set").unwrap();
        let registry = Registry::open(temp.path()).unwrap();
        let machine = barge_machine::Machine::new_without_mac("vm", "old.local")
            .unwrap()
            .with_tailscale_name(Some("old.tailnet".to_string()))
            .with_wake_command(Some(vec!["tart".to_string(), "run".to_string()]))
            .unwrap();
        registry.add(machine).unwrap();
        registry.pair_client("vm", "client-1", &[7; 32]).unwrap();
        let credentials = registry.credentials("vm").unwrap();

        let sender = FakeSender::default();
        let browser = FakeBrowser(Vec::new());
        let command = r#"["/opt/homebrew/bin/tart","run","--no-graphics","barge-display"]"#;
        machine_with(
            &arguments(&[
                "set",
                "vm",
                "--hostname",
                "new.local",
                "--mac",
                "00:11:22:33:44:55",
                "--tailscale-name",
                "vm.tailnet",
                "--wake-command",
                command,
                "--wake-timeout",
                "150",
            ]),
            true,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();

        let updated = registry.get("vm").unwrap();
        assert_eq!(updated.hostname(), "new.local");
        assert_eq!(updated.mac(), Some("00:11:22:33:44:55"));
        assert_eq!(updated.tailscale_name(), Some("vm.tailnet"));
        assert_eq!(updated.wake_timeout_s(), Some(150));
        assert_eq!(
            updated.wake_command().unwrap(),
            &[
                "/opt/homebrew/bin/tart".to_string(),
                "run".to_string(),
                "--no-graphics".to_string(),
                "barge-display".to_string()
            ]
        );
        assert_eq!(registry.credentials("vm").unwrap(), credentials);

        for (wake, timeout) in [
            ("--clear-wake-command", "--clear-wake-timeout"),
            ("--no-wake-command", "--no-wake-timeout"),
        ] {
            machine_with(
                &arguments(&[
                    "set",
                    "vm",
                    "--wake-command",
                    command,
                    "--wake-timeout",
                    "2m",
                ]),
                false,
                &registry,
                &sender,
                &browser,
            )
            .unwrap();
            assert_eq!(registry.get("vm").unwrap().wake_timeout_s(), Some(120));
            machine_with(
                &arguments(&["set", "vm", wake, timeout]),
                false,
                &registry,
                &sender,
                &browser,
            )
            .unwrap();
            let cleared = registry.get("vm").unwrap();
            assert_eq!(cleared.wake_command(), None);
            assert_eq!(cleared.wake_timeout_s(), None);
        }
        let cleared = registry.get("vm").unwrap();
        assert_eq!(cleared.wake_command(), None);
        assert_eq!(cleared.mac(), Some("00:11:22:33:44:55"));
        assert_eq!(registry.credentials("vm").unwrap(), credentials);
    }

    #[test]
    fn machine_set_cannot_clear_the_only_wake_method() {
        let temp = TempDir::new("cli-machine-set-wake-rule").unwrap();
        let registry = Registry::open(temp.path()).unwrap();
        registry
            .add(
                barge_machine::Machine::new_without_mac("vm", "localhost")
                    .unwrap()
                    .with_wake_command(Some(vec!["tart".to_string(), "run".to_string()]))
                    .unwrap(),
            )
            .unwrap();
        let sender = FakeSender::default();
        let browser = FakeBrowser(Vec::new());

        let error = machine_with(
            &arguments(&["set", "vm", "--no-wake-command"]),
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap_err();
        assert_eq!(error.kind(), barge::ErrorKind::Usage);
        assert!(error
            .message()
            .contains("machine needs a MAC or a wake command"));
        assert_eq!(
            registry.get("vm").unwrap().wake_command().unwrap(),
            &["tart".to_string(), "run".to_string()]
        );
    }

    #[test]
    fn machine_cli_add_list_and_wake_use_the_fake_sender() {
        // The fixture removes itself, even if an assertion below panics.
        let temp = TempDir::new("cli-machine").unwrap();
        let registry = Registry::open(temp.path()).unwrap();
        let sender = FakeSender::default();
        let browser = FakeBrowser(Vec::new());
        for words in [
            &[
                "add",
                "--name",
                "pc",
                "--hostname",
                "pc.local",
                "--mac",
                "00:11:22:33:44:ff",
                "--broadcast",
                "192.0.2.255",
            ][..],
            &["list"][..],
            &["wake", "pc"][..],
        ] {
            machine_with(&arguments(words), true, &registry, &sender, &browser).unwrap();
        }
        let sent = sender.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0.len(), 102);
        assert_eq!(sent[0].1, "192.0.2.255:9".parse().unwrap());
        assert_eq!(registry.list().unwrap().len(), 1);
    }

    #[test]
    fn machine_discover_and_add_from_discovery_need_no_host_or_mac() {
        let temp = TempDir::new("cli-machine-discover").unwrap();
        let registry = Registry::open(temp.path()).unwrap();
        let sender = FakeSender::default();
        let browser = FakeBrowser(vec![DiscoveredMachine {
            id: "mid-1234".to_string(),
            name: "Linux PC".to_string(),
            mode: "lan".to_string(),
            protocol_version: "1".to_string(),
            address: "192.0.2.42".to_string(),
            port: 9777,
            host: "linux-pc.local".to_string(),
        }]);
        machine_with(
            &arguments(&["discover"]),
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();
        machine_with(
            &arguments(&["add", "Linux PC"]),
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();
        let saved = registry.get("linux-pc").unwrap();
        assert_eq!(saved.id(), Some("mid-1234"));
        assert_eq!(saved.hostname(), "192.0.2.42");
        assert_eq!(saved.daemon_port(), 9777);
        assert_eq!(saved.mac(), None);

        // An mDNS reply with the same ID alone cannot move a registered machine.
        let moved = FakeBrowser(vec![DiscoveredMachine {
            id: "mid-1234".to_string(),
            name: "Linux PC".to_string(),
            mode: "lan".to_string(),
            protocol_version: "1".to_string(),
            address: "192.0.2.99".to_string(),
            port: 9777,
            host: "linux-pc.local".to_string(),
        }]);
        machine_with(&arguments(&["discover"]), true, &registry, &sender, &moved).unwrap();
        assert_eq!(registry.get("linux-pc").unwrap().hostname(), "192.0.2.42");
    }

    #[test]
    fn machine_pair_runs_x25519_flow_and_records_state_mac_and_broadcast() {
        let temp = TempDir::new("cli-machine-pair-flow").unwrap();
        let registry = Registry::open(temp.path()).unwrap();
        let sender = FakeSender::default();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let browser = FakeBrowser(vec![DiscoveredMachine {
            id: "mid-9".to_string(),
            name: "pc".to_string(),
            mode: "lan".to_string(),
            protocol_version: "1".to_string(),
            address: "127.0.0.1".to_string(),
            port,
            host: "pc.local".to_string(),
        }]);

        let daemon_keys = KeyPair::generate().unwrap();
        let daemon_pub = daemon_keys.public_key_hex();
        let server = std::thread::spawn(move || {
            let mut derived_key = None;
            let mut commitment = None;
            for step in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_http_request(&mut stream).unwrap();
                let text = String::from_utf8_lossy(&request);
                let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
                let (status, reply) = match step {
                    0 => {
                        assert!(text.starts_with("POST /v1/pair "));
                        let req: PairCommit = serde_json::from_str(body).unwrap();
                        commitment = Some(req.commitment);
                        let mut reply = PairResponse::new("req-1", &daemon_pub, 9_999_999);
                        reply.schema = PAIR_COMMIT_RESPONSE_SCHEMA.to_owned();
                        (202, serde_json::to_string(&reply).unwrap())
                    }
                    1 => {
                        assert!(text.starts_with("POST /v1/pair/req-1/reveal "));
                        let req: PairReveal = serde_json::from_str(body).unwrap();
                        let client_pub = parse_public_key(&req.public_key).unwrap();
                        assert_eq!(commitment, Some(pairing_commitment(&client_pub)));
                        derived_key = Some(
                            *daemon_keys
                                .derive_v2(&client_pub, PairRole::Daemon)
                                .unwrap()
                                .key(),
                        );
                        (
                            200,
                            serde_json::to_string(&PairStatusResponse::new(
                                "req-1",
                                PairStatus::Pending,
                                None,
                            ))
                            .unwrap(),
                        )
                    }
                    2 | 3 => {
                        assert!(text.starts_with("GET /v1/pair/req-1 "));
                        let (phase, id) = if step == 2 {
                            (PairStatus::Pending, None)
                        } else {
                            (PairStatus::Approved, Some("cid-42".to_owned()))
                        };
                        (
                            200,
                            serde_json::to_string(&PairStatusResponse::new("req-1", phase, id))
                                .unwrap(),
                        )
                    }
                    _ => {
                        assert!(text.contains("x-barge-client-id: cid-42"), "{text}");
                        (
                            200,
                            serde_json::json!({
                                "schema": "barge.machine-state/2", "power": "awake",
                                "observed_at_unix_ms": 42, "machine_id": "mid-9",
                                "mac": "aa:bb:cc:dd:ee:ff", "broadcast": "192.0.2.255",
                                "sealing_public_key": "11".repeat(32),
                            })
                            .to_string(),
                        )
                    }
                };
                let mac_header = text
                    .lines()
                    .find_map(|line| line.strip_prefix("x-barge-signature: "))
                    .map_or_else(String::new, |signature| {
                        let mac = auth::ResponseMac::new(&derived_key.unwrap(), signature);
                        let tag = mac.sign(status, "json", reply.as_bytes()).unwrap();
                        format!("{}: {tag}\r\n", auth::RESPONSE_SIGNATURE)
                    });
                write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\n{mac_header}Connection: close\r\n\r\n{reply}",
                    reply.len()
                ).unwrap();
            }
            derived_key.unwrap()
        });

        machine_with(
            &arguments(&["add", "pc"]),
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();
        machine_with(
            &arguments(&["pair", "pc", "--client-name", "MacBook"]),
            false,
            &registry,
            &sender,
            &browser,
        )
        .unwrap();

        let expected_key = server.join().unwrap();
        let creds = registry.credentials("pc").unwrap().unwrap();
        assert_eq!(creds.client_id.as_deref(), Some("cid-42"));
        assert_eq!(creds.key, expected_key);

        let updated = registry.get("pc").unwrap();
        let saved = serde_json::to_value(&updated).unwrap();
        assert_eq!(saved["daemon_pin"]["pinned_tofu"], false);
        assert_eq!(updated.mac(), Some("aa:bb:cc:dd:ee:ff"));
        assert_eq!(updated.broadcast(), std::net::Ipv4Addr::new(192, 0, 2, 255));
    }
}
