//! CLI for services on an explicitly named remote machine.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{Fallback, PlatformConstraint, RunOutcome, RunRequest, RunVersion};
use barge::{Error, ErrorKind, Result};
use barge_machine::{
    base64, source_from_checkout, start_service, DaemonClient, MachineLink, Registry,
    ServiceForward, ServicePhase, ServicePort, ServiceStatus,
};
use serde_json::json;

use crate::args::Options;
use crate::machine::machine_error;
use crate::output::document;
use crate::run::write_event;

pub(crate) fn run(arguments: &[String], json: bool) -> Result<()> {
    let Some((verb, rest)) = arguments.split_first() else {
        return Err(Error::usage(
            "use service start, forward, list, status, renew, stop or logs",
        ));
    };
    let registry = Registry::discover().map_err(machine_error)?;
    match verb.as_str() {
        "start" => start(&registry, rest, json),
        "forward" => forward(&registry, rest, json),
        "list" => {
            let options = Options::parse(rest, &[], &[])?;
            let machine = options.single("service list", "machine")?;
            let link = machine_link(&registry, &machine)?;
            let list = link
                .run(DaemonClient::service_list)
                .map_err(machine_error)?
                .value;
            if json {
                document(
                    "barge.service-list/1",
                    vec![
                        ("max_services", json!(list.max_services)),
                        ("services", json!(list.services)),
                    ],
                )
            } else {
                println!(
                    "{} of {} service slots in use",
                    list.services.len(),
                    list.max_services
                );
                for status in &list.services {
                    show_status(status, false)?;
                }
                Ok(())
            }
        }
        "status" | "renew" | "stop" | "logs" => {
            let value_flags: &[_] = if verb == "renew" { &["ttl"] } else { &[] };
            let flags: &[_] = if verb == "logs" { &["follow"] } else { &[] };
            let options = Options::parse(rest, value_flags, flags)?;
            let [machine, id] = options.positionals.as_slice() else {
                return Err(Error::usage(format!("service {verb} needs <machine> <id>")));
            };
            let link = machine_link(&registry, machine)?;
            match verb.as_str() {
                "logs" => logs(&link, id, options.flag("follow"), json),
                "stop" => show_status(&stop(&link, id)?, json),
                "renew" => {
                    let ttl = options.get("ttl").as_deref().map(parse_ttl).transpose()?;
                    let status = link
                        .run(|client| client.service_renew(id, ttl))
                        .map_err(machine_error)?
                        .value;
                    show_status(&status, json)
                }
                _ => {
                    let status = link
                        .run(|client| client.service_status(id))
                        .map_err(machine_error)?
                        .value;
                    show_status(&status, json)
                }
            }
        }
        _ => Err(Error::usage(format!("unknown service command {verb:?}"))),
    }
}

fn machine_link(registry: &Registry, name: &str) -> Result<MachineLink> {
    let machine = registry.get(name).map_err(machine_error)?;
    let credentials = registry
        .credentials(machine.name())
        .map_err(machine_error)?;
    Ok(MachineLink::for_machine(&machine, credentials))
}

fn start(registry: &Registry, arguments: &[String], json: bool) -> Result<()> {
    let separator = arguments
        .iter()
        .position(|arg| arg == "--")
        .filter(|index| *index + 1 < arguments.len())
        .ok_or_else(|| Error::usage("service start needs -- followed by command argv"))?;
    let options = Options::parse_repeated(
        &arguments[..separator],
        &["ttl", "request", "image", "cwd"],
        &["forward", "renew"],
        Some("port"),
    )?;
    let machine = options.single("service start", "machine")?;
    let ttl = options.get("ttl").as_deref().map(parse_ttl).transpose()?;
    let ports: Vec<_> = options
        .repeated
        .iter()
        .map(|port| parse_port(port))
        .collect::<Result<_>>()?;
    let forward = options.flag("forward");
    let renew = options.flag("renew");
    if forward && ports.is_empty() {
        return Err(Error::usage(
            "service start --forward requires at least one --port",
        ));
    }
    if renew && !forward {
        return Err(Error::usage("service start --renew requires --forward"));
    }
    let mut request = match options.get("request") {
        Some(path) => {
            let file = File::open(&path).map_err(|error| {
                Error::io("cannot open service request", Path::new(&path), &error)
            })?;
            serde_json::from_reader(file).map_err(|error| {
                Error::usage(format!("cannot read service request {path:?}: {error}"))
            })?
        }
        None => default_request()?,
    };
    request.version = RunVersion::V2;
    request.command = arguments[separator + 1..].to_vec();
    if let Some(cwd) = options.get("cwd") {
        request.set_cwd(Some(&cwd))?;
    }
    if let Some(image) = options.get("image") {
        request.image = Some(image);
    }
    let status = start_service(registry, &machine, &request, ttl, ports, &mut write_event)
        .map_err(machine_error)?;
    if forward {
        let bindings = status
            .ports
            .iter()
            .map(|binding| {
                (
                    binding.declared.name.clone(),
                    SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                )
            })
            .collect();
        return run_forward(
            machine_link(registry, &machine)?,
            status,
            bindings,
            renew,
            json,
        );
    }
    show_status(&status, json)
}

fn forward(registry: &Registry, arguments: &[String], json: bool) -> Result<()> {
    let options = Options::parse(arguments, &["port", "local"], &["renew"])?;
    let [machine, id] = options.positionals.as_slice() else {
        return Err(Error::usage("service forward needs <machine> <service-id>"));
    };
    let local = match options.get("local") {
        Some(value) => value
            .parse::<SocketAddrV4>()
            .ok()
            .filter(|address| *address.ip() == Ipv4Addr::LOCALHOST)
            .ok_or_else(|| Error::usage("--local must be 127.0.0.1:PORT"))?,
        None => SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    };
    let link = machine_link(registry, machine)?;
    let status = link
        .run(|client| client.service_status(id))
        .map_err(machine_error)?
        .value;
    let port = match (options.get("port"), status.ports.as_slice()) {
        (Some(port), _) => port,
        (None, [port]) => port.declared.name.clone(),
        (None, []) => {
            return Err(Error::refused(format!(
                "service {id} has no ports to forward"
            )))
        }
        (None, _) => return Err(Error::usage("select a service port with --port NAME")),
    };
    run_forward(
        link,
        status,
        vec![(port, local)],
        options.flag("renew"),
        json,
    )
}

fn run_forward(
    link: MachineLink,
    status: ServiceStatus,
    bindings: Vec<(String, SocketAddrV4)>,
    renew: bool,
    json: bool,
) -> Result<()> {
    let io_error = |error| Error::new(ErrorKind::Io, format!("service forward: {error}"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(io_error)?;
    runtime.block_on(async {
        use tokio::signal::unix::{signal, SignalKind};

        let mut interrupt = signal(SignalKind::interrupt()).map_err(io_error)?;
        let id = status.id.clone();
        let forward = ServiceForward::bind(link, status, bindings).await.map_err(machine_error)?;
        let ports: Vec<_> = forward.ports().collect();
        if json {
            document("barge.service-forward/1", vec![("service", json!(id)), ("forwards", json!(ports))])?;
        } else {
            let mut stdout = io::stdout().lock();
            for port in ports {
                writeln!(stdout, "{id} {}  http://{}", port.port, port.local_address).map_err(io_error)?;
            }
            stdout.flush().map_err(io_error)?;
        }
        tokio::select! {
            _ = interrupt.recv() => Err(Error::refused("service forward interrupted")),
            result = forward.run(renew, |port, error| eprintln!("barge: service port {port}: {error}")) => {
                result.map_err(machine_error)
            }
        }
    })
}

fn default_request() -> Result<RunRequest> {
    let (owner, source) = source_from_checkout(Path::new(".")).map_err(machine_error)?;
    Ok(RunRequest {
        platform: PlatformConstraint::Any,
        needs: Default::default(),
        image: None,
        source,
        version: RunVersion::V2,
        prepare: None,
        command: Vec::new(),
        cwd: None,
        command_offline: false,
        env: BTreeMap::new(),
        env_place_defaults: BTreeMap::new(),
        budget: Duration::ZERO,
        fallback: Fallback::RemoteOnly,
        container_project: None,
        owner,
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        submodules: None,
    })
}

fn parse_ttl(text: &str) -> Result<u64> {
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let seconds = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => {
            return Err(Error::usage(
                "--ttl uses whole seconds or a suffix of s, m, h or d",
            ))
        }
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(seconds))
        .filter(|ttl| *ttl > 0)
        .ok_or_else(|| Error::usage("--ttl must be a positive duration"))
}

fn parse_port(text: &str) -> Result<ServicePort> {
    let parse_error = || Error::usage(format!("invalid --port {text:?}, expected NAME=PORT"));
    let (name, port) = text.split_once('=').ok_or_else(parse_error)?;
    if name.is_empty() {
        return Err(parse_error());
    }
    let port = port
        .parse()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(parse_error)?;
    Ok(ServicePort {
        name: name.to_owned(),
        port,
    })
}

fn stop(link: &MachineLink, id: &str) -> Result<ServiceStatus> {
    let mut status = link
        .run(|client| client.service_stop(id))
        .map_err(machine_error)?
        .value;
    let deadline = Instant::now() + Duration::from_secs(60);
    while status.phase != ServicePhase::Finished {
        if Instant::now() >= deadline {
            return Err(Error::new(
                ErrorKind::UnknownState,
                format!("service {id} has not confirmed teardown"),
            ));
        }
        thread::sleep(Duration::from_millis(100));
        status = link
            .run(|client| client.service_status(id))
            .map_err(machine_error)?
            .value;
    }
    if let Some(RunOutcome::Infrastructure { reason, .. }) = &status.outcome {
        return Err(Error::new(
            ErrorKind::UnknownState,
            format!("service {id} ended with an infrastructure error: {reason}"),
        ));
    }
    Ok(status)
}

fn show_status(status: &ServiceStatus, json: bool) -> Result<()> {
    if json {
        return document(
            "barge.service-status/1",
            vec![
                ("id", json!(status.id)),
                ("phase", json!(status.phase)),
                ("lease_until_unix_ms", json!(status.lease_until_unix_ms)),
                ("lease_ttl_s", json!(status.lease_ttl_s)),
                ("lease_remaining_ms", json!(status.lease_remaining_ms)),
                ("ports", json!(status.ports)),
                ("active_tunnels", json!(status.active_tunnels)),
                ("lease_expired", json!(status.lease_expired)),
                ("outcome", json!(status.outcome)),
            ],
        );
    }
    println!(
        "{}  {:?}  lease until {}",
        status.id, status.phase, status.lease_until_unix_ms
    );
    if let Some(count) = status.active_tunnels {
        println!("  {count} active tunnels");
    }
    for port in &status.ports {
        if let Some(address) = port.address {
            println!("  {}  {address}", port.declared.name);
        } else {
            println!("  {}  awaiting allocation", port.declared.name);
        }
    }
    if let Some(outcome) = &status.outcome {
        println!("  {outcome:?}");
    }
    Ok(())
}

fn logs(link: &MachineLink, id: &str, follow: bool, json: bool) -> Result<()> {
    let log_error =
        |error| Error::new(ErrorKind::Io, format!("cannot stream service log: {error}"));
    if !follow {
        let log = link
            .run(|client| client.service_logs(id))
            .map_err(machine_error)?
            .value;
        if json {
            return document(
                "barge.service-log/1",
                vec![("content_base64", json!(log.content_base64))],
            );
        }
        let bytes = base64::decode(&log.content_base64).ok_or_else(|| {
            Error::new(
                ErrorKind::UnknownState,
                "daemon returned invalid service log bytes",
            )
        })?;
        return io::stdout().lock().write_all(&bytes).map_err(log_error);
    }

    let mut reader = link
        .run(|client| client.service_follow_logs(id))
        .map_err(machine_error)?
        .value;
    if !json {
        io::copy(&mut reader, &mut io::stdout().lock()).map_err(log_error)?;
        return Ok(());
    }
    let mut chunk = [0; 4096];
    loop {
        let count = reader.read(&mut chunk).map_err(log_error)?;
        if count == 0 {
            return Ok(());
        }
        document(
            "barge.service-log/1",
            vec![("content_base64", json!(base64::encode(&chunk[..count])))],
        )?;
    }
}
