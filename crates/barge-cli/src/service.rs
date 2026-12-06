//! CLI for services on an explicitly named remote machine.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{Fallback, PlatformConstraint, RunOutcome, RunOwner, RunRequest, RunVersion};
use barge::{Error, ErrorKind, Result};
use barge_machine::{
    base64, sanitize_service_name, source_from_checkout, start_service_named,
    validate_service_name, DaemonClient, ForwardedPort, MachineLink, Registry, ServiceForward,
    ServicePhase, ServicePort, ServiceStatus,
};
use serde_json::json;

use crate::args::Options;
use crate::machine::machine_error;
use crate::output::document;
use crate::run::write_event;
use crate::service_gateway::{GatewaySession, GATEWAY_ROUTE_LEASE};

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
            let (_, link) = machine_link(&registry, &machine)?;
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
            let (_, link) = machine_link(&registry, machine)?;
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

fn machine_link(registry: &Registry, name: &str) -> Result<(String, MachineLink)> {
    let machine = registry.get(name).map_err(machine_error)?;
    let credentials = registry
        .credentials(machine.name())
        .map_err(machine_error)?;
    Ok((
        machine.name().to_owned(),
        MachineLink::for_machine(&machine, credentials),
    ))
}

fn start(registry: &Registry, arguments: &[String], json: bool) -> Result<()> {
    let separator = arguments
        .iter()
        .position(|arg| arg == "--")
        .filter(|index| *index + 1 < arguments.len())
        .ok_or_else(|| Error::usage("service start needs -- followed by command argv"))?;
    let options = Options::parse_repeated(
        &arguments[..separator],
        &["ttl", "request", "image", "cwd", "name"],
        &["forward", "renew", "no-names"],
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
    let no_names = options.flag("no-names");
    if forward && ports.is_empty() {
        return Err(Error::usage(
            "service start --forward requires at least one --port",
        ));
    }
    if renew && !forward {
        return Err(Error::usage("service start --renew requires --forward"));
    }
    if no_names && !forward {
        return Err(Error::usage("service start --no-names requires --forward"));
    }
    let explicit_name = options
        .get("name")
        .as_deref()
        .map(validate_service_name)
        .transpose()
        .map_err(machine_error)?;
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
    let service_name = match explicit_name {
        Some(name) => name,
        None => default_service_name(&request.owner),
    };
    let status = start_service_named(
        registry,
        &machine,
        &request,
        ttl,
        ports,
        Some(&service_name),
        &mut write_event,
    )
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
        let (machine_name, link) = machine_link(registry, &machine)?;
        return run_forward(
            link,
            &machine_name,
            status,
            Some(&service_name),
            bindings,
            renew,
            no_names,
            json,
        );
    }
    show_status(&status, json)
}

fn default_service_name(owner: &RunOwner) -> String {
    match owner {
        RunOwner::Checkout(path) => path
            .file_name()
            .and_then(|name| name.to_str())
            .map(sanitize_service_name)
            .unwrap_or_else(|| "service".to_owned()),
        _ => "service".to_owned(),
    }
}

fn forward(registry: &Registry, arguments: &[String], json: bool) -> Result<()> {
    let options = Options::parse(arguments, &["port", "local"], &["renew", "no-names"])?;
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
    let (machine_name, link) = machine_link(registry, machine)?;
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
        &machine_name,
        status,
        None,
        vec![(port, local)],
        options.flag("renew"),
        options.flag("no-names"),
        json,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper separating CLI flags from runtime dispatch"
)]
fn run_forward(
    link: MachineLink,
    machine_name: &str,
    status: ServiceStatus,
    fallback_name: Option<&str>,
    bindings: Vec<(String, SocketAddrV4)>,
    renew: bool,
    no_names: bool,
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
        let mut terminate = signal(SignalKind::terminate()).map_err(io_error)?;
        run_forward_async(
            link,
            machine_name,
            status,
            fallback_name,
            bindings,
            renew,
            no_names,
            None,
            GATEWAY_ROUTE_LEASE,
            |id, ports| print_forwards(id, ports, json),
            async move {
                tokio::select! {
                    _ = interrupt.recv() => Error::refused("service forward interrupted"),
                    _ = terminate.recv() => Error::refused("service forward terminated"),
                }
            },
        )
        .await
    })
}

fn print_forwards(id: &str, ports: &[ForwardedPort], json: bool) -> Result<()> {
    let io_error = |error| Error::new(ErrorKind::Io, format!("service forward: {error}"));
    if json {
        return document(
            "barge.service-forward/1",
            vec![("service", json!(id)), ("forwards", json!(ports))],
        );
    }
    let mut stdout = io::stdout().lock();
    for port in ports {
        writeln!(stdout, "{}", format_forward_line(id, port)).map_err(io_error)?;
    }
    stdout.flush().map_err(io_error)
}

fn format_forward_line(id: &str, port: &ForwardedPort) -> String {
    if let Some(url) = &port.url {
        format!("{id} {}  {url}  http://{}", port.port, port.local_address)
    } else {
        format!("{id} {}  http://{}", port.port, port.local_address)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared test and production forward runner with injected gateway and stop signal"
)]
pub(crate) async fn run_forward_async(
    link: MachineLink,
    machine_name: &str,
    status: ServiceStatus,
    fallback_name: Option<&str>,
    bindings: Vec<(String, SocketAddrV4)>,
    renew: bool,
    no_names: bool,
    gateway_control: Option<&Path>,
    lease: Duration,
    on_ready: impl FnOnce(&str, &[ForwardedPort]) -> Result<()>,
    stop: impl std::future::Future<Output = Error>,
) -> Result<()> {
    let id = status.id.clone();
    let total_ports = status.ports.len();
    let service_name = status
        .name
        .clone()
        .or_else(|| fallback_name.map(ToOwned::to_owned))
        .unwrap_or_else(|| sanitize_service_name(&id));
    let forward = ServiceForward::bind(link, status, bindings)
        .await
        .map_err(machine_error)?;
    let bound_ports: Vec<ForwardedPort> = forward.ports().cloned().collect();
    let (ports, mut gateway) = if no_names {
        (bound_ports, None)
    } else {
        GatewaySession::register_for_forward(
            gateway_control,
            bound_ports,
            &id,
            &service_name,
            machine_name,
            total_ports,
            lease,
        )
        .await
    };
    if let Err(error) = on_ready(&id, &ports) {
        if let Some(session) = gateway {
            session.unregister_all().await;
        }
        return Err(error);
    }
    let outcome = tokio::select! {
        reason = stop => Err(reason),
        result = forward.run(renew, |port, error| eprintln!("barge: service port {port}: {error}")) => {
            result.map_err(machine_error)
        }
        () = async {
            match gateway.as_mut() {
                Some(session) => session.renew_loop().await,
                None => std::future::pending::<()>().await,
            }
        } => unreachable!("renew_loop never returns"),
    };
    if let Some(session) = gateway {
        session.unregister_all().await;
    }
    outcome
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
        let mut fields = vec![("id", json!(status.id))];
        if let Some(name) = &status.name {
            fields.push(("name", json!(name)));
        }
        fields.extend([
            ("phase", json!(status.phase)),
            ("lease_until_unix_ms", json!(status.lease_until_unix_ms)),
            ("lease_ttl_s", json!(status.lease_ttl_s)),
            ("lease_remaining_ms", json!(status.lease_remaining_ms)),
            ("ports", json!(status.ports)),
            ("active_tunnels", json!(status.active_tunnels)),
            ("lease_expired", json!(status.lease_expired)),
            ("outcome", json!(status.outcome)),
        ]);
        return document("barge.service-status/1", fields);
    }
    if let Some(name) = &status.name {
        println!(
            "{}  {name}  {:?}  lease until {}",
            status.id, status.phase, status.lease_until_unix_ms
        );
    } else {
        println!(
            "{}  {:?}  lease until {}",
            status.id, status.phase, status.lease_until_unix_ms
        );
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn default_service_name_uses_sanitized_checkout_dir_name() {
        assert_eq!(
            default_service_name(&RunOwner::Checkout(PathBuf::from("/Users/tom/My_App.v2"))),
            "my-app-v2"
        );
        assert_eq!(
            default_service_name(&RunOwner::Checkout(PathBuf::from("/"))),
            "service"
        );
    }

    #[test]
    fn service_start_rejects_invalid_name_and_no_names_without_forward() {
        let registry = Registry::open_read_only(Path::new("/nonexistent-state")).unwrap();
        let err = start(
            &registry,
            &[
                "bazzite".to_owned(),
                "--name".to_owned(),
                "bad.name".to_owned(),
                "--".to_owned(),
                "true".to_owned(),
            ],
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Usage);

        let err = start(
            &registry,
            &[
                "bazzite".to_owned(),
                "--no-names".to_owned(),
                "--".to_owned(),
                "true".to_owned(),
            ],
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Usage);
    }

    #[test]
    fn forward_line_formats_with_and_without_gateway_url() {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41234);
        let plain = ForwardedPort {
            port: "http".to_owned(),
            local_address: addr,
            url: None,
        };
        assert_eq!(
            format_forward_line("svc-1", &plain),
            "svc-1 http  http://127.0.0.1:41234"
        );
        let named = ForwardedPort {
            port: "http".to_owned(),
            local_address: addr,
            url: Some("https://proof.bazzite.test".to_owned()),
        };
        assert_eq!(
            format_forward_line("svc-1", &named),
            "svc-1 http  https://proof.bazzite.test  http://127.0.0.1:41234"
        );
    }
}
