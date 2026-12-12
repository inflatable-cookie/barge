use std::path::{Path, PathBuf};
use std::time::Duration;

use std::io::Write;

use barge::{Error, ErrorKind, Result};
use barge_gateway::{
    elect, elect_replacing, Client, Config, Election, Owner, Paths, Route, TcpAlias,
};
use serde_json::json;
use tokio::signal::unix::{signal, SignalKind};

use crate::output::write_document;

mod import;
mod install;

const IDENTITY: &str = "barge";

pub(crate) fn gateway(args: &[String], json: bool) -> Result<()> {
    let Some((command, rest)) = args.split_first() else {
        return Err(usage());
    };
    #[cfg(target_os = "macos")]
    if command == barge_gateway::bind_broker::ENTRY {
        let [operator] = rest else {
            return Err(usage());
        };
        let uid = operator.parse().map_err(|_| usage())?;
        init_logging();
        return barge_gateway::bind_broker::serve_launchd(uid).map_err(io_error);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(io_error)?;
    runtime.block_on(dispatch(
        command,
        rest,
        json,
        paths,
        production_config,
        std::io::stdout(),
    ))
}

async fn dispatch(
    command: &str,
    rest: &[String],
    json: bool,
    paths: impl Fn() -> Result<Paths>,
    start_config: impl FnOnce(Paths, bool) -> Result<Config>,
    mut output: impl Write,
) -> Result<()> {
    match command {
        "install" | "uninstall" => install::run(command == "install", rest, json).await,
        "start" if json => Err(Error::usage("gateway start does not support --json")),
        "start" => {
            let mut replace = false;
            let mut high_ports = false;
            for flag in rest {
                match flag.as_str() {
                    "--replace" if !replace => replace = true,
                    "--high-ports" if cfg!(target_os = "linux") && !high_ports => high_ports = true,
                    _ => return Err(usage()),
                }
            }
            serve(start_config(paths()?, high_ports)?, replace).await
        }
        "stop" if rest.is_empty() => stop(json, paths, output).await,
        "status" if rest.is_empty() => {
            if json {
                // The v1 document stays a status object: only a live host
                // produces one. Installed-but-not-hosting is human output.
                let status = client(paths).await?.status().await.map_err(gateway_error)?;
                return write_document(
                    output,
                    "barge.gateway.status/1",
                    vec![("status", json!(status))],
                );
            }
            let installed = install::barge_installed();
            let control = paths()?.control;
            let status = match Client::connect(&control).await {
                Ok(mut client) => client.status().await.map_err(gateway_error)?,
                // An older donor cannot serve `status`, but the probe
                // still names its tool and protocol through the
                // incompatible handshake, so the operator sees who must
                // update or stop.
                Err(barge_gateway::Error::Incompatible { client: ours, host }) => {
                    let tool = Client::probe(&control)
                        .await
                        .ok()
                        .and_then(|probe| probe.identity);
                    let Some(tool) = tool else {
                        return Err(gateway_error(barge_gateway::Error::Incompatible {
                            client: ours,
                            host,
                        }));
                    };
                    writeln!(
                        output,
                        "{tool} (protocol {host}) hosts the gateway with an older protocol \
                         that Barge (needs {ours} or later) cannot take over; update or stop \
                         {tool} so the Barge agent can host",
                    )
                    .map_err(io_error)?;
                    if installed {
                        writeln!(
                            output,
                            "Barge gateway is installed but not hosting (hosted by {tool})",
                        )
                        .map_err(io_error)?;
                    }
                    return Ok(());
                }
                Err(barge_gateway::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    if installed {
                        writeln!(
                            output,
                            "Barge gateway is installed but no gateway is running"
                        )
                        .map_err(io_error)?;
                    } else {
                        writeln!(output, "found no running gateway").map_err(io_error)?;
                    }
                    return Ok(());
                }
                Err(error) => return Err(gateway_error(error)),
            };
            let foreign = status.identity != IDENTITY;
            writeln!(
                output,
                "{} (PID {}) serves DNS {} and HTTP(S) {} / {} · {} routes",
                status.identity,
                status.pid,
                status.endpoints.dns,
                status.endpoints.http,
                status.endpoints.https,
                status.stats.routes
            )
            .map_err(io_error)?;
            if foreign && installed {
                writeln!(
                    output,
                    "Barge gateway is installed but not hosting (hosted by {})",
                    status.identity
                )
                .map_err(io_error)?;
            }
            Ok(())
        }
        "routes" if rest.is_empty() => {
            let routes = client(paths).await?.list().await.map_err(gateway_error)?;
            if json {
                write_routes_json(output, &routes)
            } else {
                for entry in routes {
                    println!(
                        "{} → {} ({})",
                        entry.route.name,
                        route_target(&entry.route),
                        entry.route.owner.tool
                    );
                }
                Ok(())
            }
        }
        "import" => {
            let options = crate::args::Options::parse(rest, &[], &["dry-run"])?;
            let [file] = options.positionals.as_slice() else {
                return Err(usage());
            };
            let dry_run = options.flag("dry-run");
            import::run(Path::new(file), dry_run, json, || Ok(paths()?.control)).await
        }
        "add" => {
            let route = parse_route(rest)?;
            let entry = client(paths)
                .await?
                .register(route)
                .await
                .map_err(gateway_error)?;
            if json {
                write_document(
                    output,
                    "barge.gateway.register/1",
                    vec![("route", json!(entry))],
                )
            } else {
                println!(
                    "added route {} to {}",
                    entry.route.name,
                    route_target(&entry.route)
                );
                Ok(())
            }
        }
        "remove" => {
            let [name, tool, token] = rest else {
                return Err(usage());
            };
            let removed = client(paths)
                .await?
                .unregister(name, &Owner::new(tool, token))
                .await
                .map_err(gateway_error)?;
            if json {
                write_document(
                    output,
                    "barge.gateway.unregister/1",
                    vec![("name", json!(name)), ("removed", json!(removed))],
                )
            } else {
                println!(
                    "{}",
                    if removed {
                        format!("removed route {name}")
                    } else {
                        format!("found no route named {name}")
                    }
                );
                Ok(())
            }
        }
        _ => Err(usage()),
    }
}

fn write_routes_json(writer: impl Write, routes: &[barge_gateway::RouteEntry]) -> Result<()> {
    write_document(
        writer,
        import::ROUTES_SCHEMA,
        vec![("routes", json!(routes))],
    )
}

fn parse_route(args: &[String]) -> Result<Route> {
    let [name, upstream, tool, token, flags @ ..] = args else {
        return Err(usage());
    };
    let mut tls = false;
    let mut tcp = None;
    let mut checkout = None;
    let mut lease = None;
    let mut flags = flags;
    while !flags.is_empty() {
        match flags {
            [flag, remaining @ ..] if flag == "--tls" && !tls => {
                tls = true;
                flags = remaining;
            }
            [flag, bind, target, remaining @ ..] if flag == "--tcp" && tcp.is_none() => {
                tcp = Some(TcpAlias {
                    bind: bind
                        .parse()
                        .map_err(|_| Error::usage("--tcp needs an IPv4 loopback IP and port"))?,
                    target: target.clone(),
                });
                flags = remaining;
            }
            [flag, path, remaining @ ..] if flag == "--checkout" && checkout.is_none() => {
                checkout = Some(PathBuf::from(path));
                flags = remaining;
            }
            [flag, duration, remaining @ ..] if flag == "--lease" && lease.is_none() => {
                lease = Some(crate::args::positive_duration("lease", duration)?);
                flags = remaining;
            }
            _ => return Err(usage()),
        }
    }
    let mut owner = Owner::new(tool, token);
    owner.checkout = checkout;
    let mut route = if upstream == "-" {
        Route::tcp_only(
            name,
            tcp.ok_or_else(|| Error::usage("a TCP-only route needs --tcp"))?,
            owner,
        )
    } else {
        let mut route = Route::new(name, upstream, owner);
        route.tcp = tcp;
        route
    };
    route.tls = tls;
    route.lease = lease;
    route.validate().map_err(gateway_error)?;
    Ok(route)
}

fn route_target(route: &Route) -> &str {
    route
        .upstream
        .as_deref()
        .or_else(|| route.tcp.as_ref().map(|alias| alias.target.as_str()))
        .unwrap_or("unconfigured")
}

async fn stop(json: bool, paths: impl Fn() -> Result<Paths>, output: impl Write) -> Result<()> {
    let stopped = match client(paths).await {
        Ok(mut client) => {
            client
                .stop(IDENTITY)
                .await
                .map_err(|error| Error::refused(error.to_string()))?;
            true
        }
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if json {
        write_document(
            output,
            "barge.gateway.stop/1",
            vec![("stopped", json!(stopped))],
        )
    } else {
        println!(
            "{}",
            if stopped {
                "requested gateway stop"
            } else {
                "found no running gateway"
            }
        );
        Ok(())
    }
}

fn usage() -> Error {
    Error::usage("see barge gateway --help")
}

fn paths() -> Result<Paths> {
    Paths::production().map_err(gateway_error)
}

async fn client(paths: impl Fn() -> Result<Paths>) -> Result<Client> {
    Client::connect(paths()?.control)
        .await
        .map_err(gateway_error)
}

fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .try_init();
}

fn production_config(paths: Paths, high_ports: bool) -> Result<Config> {
    let mut config = install::configure(Config::new(paths))?;
    #[cfg(target_os = "macos")]
    {
        config.use_bind_broker = true;
    }
    if high_ports {
        config = config.with_high_ports();
    }
    Ok(config)
}

/// Errors from a replacing election that are worth retrying inside the agent
/// instead of exiting 1 into a launchd KeepAlive loop. An older donor without
/// transactional handoff (protocol < 4), a changed donor, a handshake refusal,
/// or an aborted/unacknowledged/uncommitted handoff all leave a live donor
/// running or can recover on the next attempt; invalid offers, newer hosts, and
/// local preparation/I/O failures exit immediately.
fn replace_retryable(error: &barge_gateway::Error) -> bool {
    use barge_gateway::{Error as Gateway, HandoffError};
    match error {
        Gateway::Incompatible { client, host } => host < client,
        Gateway::Handoff(handoff) => match handoff {
            HandoffError::DonorChanged { .. }
            | HandoffError::Refused { .. }
            | HandoffError::Aborted
            | HandoffError::NotAcknowledged
            | HandoffError::NotCommitted => true,
            HandoffError::InvalidOffer(_) => false,
            _ => false,
        },
        _ => false,
    }
}

fn replace_refusal(error: &barge_gateway::Error, donor: Option<&str>) -> String {
    match error {
        barge_gateway::Error::Incompatible { client, host } => format!(
            "gateway hosted by {} uses protocol {host} without transactional handoff \
             (needs {client} or later); waiting for it to update or stop",
            donor.unwrap_or("(unknown)"),
        ),
        _ => error.to_string(),
    }
}

async fn serve(mut config: Config, replace: bool) -> Result<()> {
    init_logging();
    config.identity = IDENTITY.to_owned();
    config.control_shutdown = true;
    let mut terminate = signal(SignalKind::terminate()).map_err(io_error)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(io_error)?;
    if !replace {
        let result = elect(config).await.map_err(gateway_error)?;
        let Election::Host(host) = result else {
            return Err(Error::refused(
                "a gateway is already running; use gateway status or explicit gateway start --replace",
            ));
        };
        eprintln!("started gateway at {}", host.endpoints().https);
        host.serve(async {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        })
        .await;
        return Ok(());
    }
    // The installed agent reclaims hosting through the transactional handoff.
    // Handoff refusals back off inside this process so KeepAlive does not
    // spin on exit 1 while a foreign (possibly older) host keeps serving.
    let mut backoff = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(30);
    loop {
        match replace_once(&config).await {
            Ok(ReplaceOutcome::Elected(Election::Host(host))) => {
                eprintln!("started gateway at {}", host.endpoints().https);
                host.serve(async {
                    tokio::select! {
                        _ = terminate.recv() => {}
                        _ = interrupt.recv() => {}
                    }
                })
                .await;
                return Ok(());
            }
            Ok(ReplaceOutcome::Elected(_)) => {
                eprintln!(
                    "barge gateway: a gateway is already running; retrying takeover in {}s",
                    backoff.as_secs()
                );
            }
            Ok(ReplaceOutcome::Retry { message }) => {
                eprintln!(
                    "barge gateway: {message}; retrying takeover in {}s",
                    backoff.as_secs()
                );
            }
            Err(error) => return Err(gateway_error(error)),
        }
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            _ = terminate.recv() => return Ok(()),
            _ = interrupt.recv() => return Ok(()),
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// One replacing-election attempt. Handoff refusals that deserve a retry
/// carry the refusal message with the donor named, instead of exiting.
enum ReplaceOutcome {
    Elected(Election),
    Retry { message: String },
}

async fn replace_once(
    config: &Config,
) -> std::result::Result<ReplaceOutcome, barge_gateway::Error> {
    // Observe the live donor before replacing so a host started after this
    // pre-check cannot be displaced: the handoff refuses a changed donor.
    // The probe is version-tolerant, so an older donor still names itself
    // through the incompatible handshake and the retry can identify it.
    let donor = Client::probe(&config.paths.control)
        .await
        .ok()
        .and_then(|probe| probe.identity);
    match elect_replacing(config.clone(), donor.as_deref()).await {
        Ok(election) => Ok(ReplaceOutcome::Elected(election)),
        Err(error) if replace_retryable(&error) => Ok(ReplaceOutcome::Retry {
            message: replace_refusal(&error, donor.as_deref()),
        }),
        Err(error) => Err(error),
    }
}

/// Best-effort view of the answering host: the status when any host
/// answers, regardless of identity, and `None` when no host answers or the
/// handshake fails (including a protocol mismatch, which replacing
/// contenders probe separately through `Client::probe`).
pub(super) async fn current_host_status(control: &Path) -> Option<barge_gateway::Status> {
    tokio::time::timeout(Duration::from_secs(2), async {
        Client::connect(control).await?.status().await
    })
    .await
    .ok()?
    .ok()
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

fn gateway_error(error: barge_gateway::Error) -> Error {
    use barge_gateway::{Error as Gateway, HandoffError};
    let kind = match &error {
        Gateway::Invalid(_) => ErrorKind::Usage,
        Gateway::Conflict { .. }
        | Gateway::Incompatible { .. }
        | Gateway::Bind { .. }
        | Gateway::Handoff(HandoffError::DonorChanged { .. } | HandoffError::Refused { .. }) => {
            ErrorKind::Refused
        }
        Gateway::NotFound(_) => ErrorKind::NotFound,
        Gateway::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            ErrorKind::NotFound
        }
        Gateway::Io(_) => ErrorKind::Io,
        _ => ErrorKind::UnknownState,
    };
    Error::new(kind, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::DirBuilderExt;

    use super::*;

    async fn fixture_command(
        paths: &Paths,
        verb: &str,
        rest: &[&str],
        json: bool,
        output: impl Write,
    ) -> Result<()> {
        let arguments: Vec<_> = ["gateway", verb]
            .into_iter()
            .chain(rest.iter().copied())
            .map(str::to_owned)
            .collect();
        let canonical = crate::usage::canonical_arguments(&arguments);
        let arguments = canonical.as_deref().unwrap_or(&arguments);
        assert!(crate::usage::known_command(arguments));
        dispatch(
            &arguments[1],
            &arguments[2..],
            json,
            || Ok(paths.clone()),
            |paths, _| Ok(Config::private(paths.state)),
            output,
        )
        .await
    }

    #[tokio::test]
    async fn legacy_and_canonical_verbs_control_private_gateway_hosts() {
        let mut responses = Vec::new();
        for (start, add, remove, stop) in [
            ("start", "add", "remove", "stop"),
            ("serve", "register", "unregister", "down"),
        ] {
            // Oxide's scratch path can exceed the Unix socket address limit.
            let temp = tempfile::Builder::new()
                .prefix("gw-")
                .tempdir_in("/tmp")
                .unwrap();
            let paths = Paths::new(temp.path().join("host"));
            let host = fixture_command(&paths, start, &[], false, std::io::sink());
            let commands = async {
                // The socket is created by the real start handler. The
                // protocol handshake then confirms the listener is serving.
                while !paths.control.exists() {
                    tokio::task::yield_now().await;
                }
                let mut client = Client::connect(&paths.control).await.unwrap();
                let status = client.status().await.unwrap();
                assert_eq!(status.identity, IDENTITY);
                assert!(status.endpoints.http.ip().is_loopback());
                assert!(client.list().await.unwrap().is_empty());

                let mut added = Vec::new();
                fixture_command(
                    &paths,
                    add,
                    &["alias.test", "127.0.0.1:3000", "test-tool", "test-claim"],
                    true,
                    &mut added,
                )
                .await?;
                let routes = client.list().await.unwrap();
                assert_eq!(routes.len(), 1);
                assert_eq!(routes[0].route.name, "alias.test");
                assert_eq!(routes[0].route.upstream.as_deref(), Some("127.0.0.1:3000"));
                let added: serde_json::Value = serde_json::from_slice(&added).unwrap();
                assert_eq!(
                    added,
                    json!({"schema":"barge.gateway.register/1","data":{"route":routes[0]}})
                );

                let mut removed = Vec::new();
                fixture_command(
                    &paths,
                    remove,
                    &["alias.test", "test-tool", "test-claim"],
                    true,
                    &mut removed,
                )
                .await?;
                assert!(client.list().await.unwrap().is_empty());
                let removed: serde_json::Value = serde_json::from_slice(&removed).unwrap();
                assert_eq!(
                    removed,
                    json!({"schema":"barge.gateway.unregister/1","data":{"name":"alias.test","removed":true}})
                );
                drop(client);

                let mut stopped = Vec::new();
                fixture_command(&paths, stop, &[], true, &mut stopped).await?;
                let stopped: serde_json::Value = serde_json::from_slice(&stopped).unwrap();
                assert_eq!(
                    stopped,
                    json!({"schema":"barge.gateway.stop/1","data":{"stopped":true}})
                );
                Ok([added, removed, stopped])
            };
            let ((), documents) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::try_join!(host, commands)
            })
            .await
            .expect("gateway started and stopped")
            .unwrap();
            assert!(!paths.control.exists(), "{stop} left the gateway running");
            responses.push(documents);
        }
        assert_eq!(responses[0], responses[1]);
    }

    #[test]
    fn older_donor_gets_clear_refusal_instead_of_a_crash_loop() {
        let error = barge_gateway::Error::Incompatible { client: 4, host: 3 };
        assert!(replace_retryable(&error));
        let message = replace_refusal(&error, Some("effigy"));
        assert!(
            message.contains("effigy"),
            "refusal names the donor: {message}"
        );
        assert!(
            message.contains("protocol 3"),
            "refusal names the old protocol: {message}"
        );
        assert!(
            message.contains("waiting"),
            "refusal says the agent waits: {message}"
        );
    }

    #[test]
    fn replace_retryable_classifies_every_handoff_and_gateway_error() {
        use barge_gateway::{Error as Gateway, HandoffError};

        // Retryable handoff and compatibility failures.
        for retryable in [
            Gateway::Incompatible { client: 4, host: 3 },
            Gateway::Handoff(HandoffError::DonorChanged {
                expected: "effigy".to_owned(),
                actual: Some("other".to_owned()),
            }),
            Gateway::Handoff(HandoffError::Refused { host_version: 4 }),
            Gateway::Handoff(HandoffError::Aborted),
            Gateway::Handoff(HandoffError::NotAcknowledged),
            Gateway::Handoff(HandoffError::NotCommitted),
        ] {
            assert!(
                replace_retryable(&retryable),
                "expected retryable: {retryable:?}"
            );
        }

        // Non-retryable handoff, newer-host, and local/control failures.
        for non_retryable in [
            Gateway::Incompatible { client: 4, host: 5 },
            Gateway::Handoff(HandoffError::InvalidOffer(
                "handoff returned a duplicate TCP endpoint".to_owned(),
            )),
            Gateway::Invalid("bad".to_owned()),
            Gateway::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            )),
            Gateway::Protocol("unexpected reply type".to_owned()),
            Gateway::Remote("failed".to_owned()),
            Gateway::NotFound("app.test".to_owned()),
            Gateway::Conflict {
                name: "app.test".to_owned(),
                reason: "held".to_owned(),
            },
            Gateway::Certificate {
                name: "app.test".to_owned(),
                reason: "untrusted".to_owned(),
            },
            Gateway::Bind {
                service: "HTTP",
                address: std::net::SocketAddr::from(([127, 0, 0, 1], 80)),
                source: std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"),
            },
        ] {
            assert!(
                !replace_retryable(&non_retryable),
                "expected non-retryable: {non_retryable:?}"
            );
        }
    }

    /// Hold the election lock and answer handshakes as a pre-protocol-4
    /// donor, so a replacing contender must take the handoff path and fail
    /// with `Incompatible` instead of electing cold.
    async fn pose_as_old_donor(
        paths: &Paths,
        identity: &str,
        version: u32,
    ) -> (std::fs::File, tokio::task::JoinHandle<()>) {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&paths.state)
            .unwrap();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        // SAFETY: flock takes a valid open file descriptor and only locks
        // this test's lock file; it has no other preconditions.
        let held =
            unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) };
        assert_eq!(held, 0, "the fake donor holds the election lock");
        let listener = tokio::net::UnixListener::bind(&paths.control).unwrap();
        std::fs::set_permissions(&paths.control, std::fs::Permissions::from_mode(0o600)).unwrap();
        let identity = identity.to_owned();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let identity = identity.clone();
                tokio::spawn(async move {
                    let mut len = [0u8; 4];
                    if stream.read_exact(&mut len).await.is_err() {
                        return;
                    }
                    let n = u32::from_be_bytes(len) as usize;
                    if n == 0 || n > 1024 {
                        return;
                    }
                    let mut buf = vec![0u8; n];
                    if stream.read_exact(&mut buf).await.is_err() {
                        return;
                    }
                    let reply = serde_json::json!({"version": version, "identity": identity});
                    let bytes = serde_json::to_vec(&reply).unwrap();
                    if stream
                        .write_all(&(bytes.len() as u32).to_be_bytes())
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let _ = stream.write_all(&bytes).await;
                });
            }
        });
        (lock, task)
    }

    #[tokio::test]
    async fn old_protocol_donor_is_named_and_retried() {
        // Oxide's scratch path can exceed the Unix socket address limit.
        let temp = tempfile::Builder::new()
            .prefix("gw-olddonor-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::new(temp.path().join("host"));
        let (_lock, donor) = pose_as_old_donor(&paths, "effigy", 3).await;
        // The probe names the old donor through the incompatible handshake.
        let probe = Client::probe(&paths.control).await.unwrap();
        assert_eq!(probe.identity.as_deref(), Some("effigy"));
        assert_eq!(probe.version, 3);
        // The status path cannot speak to it, so readiness sees no host.
        assert!(current_host_status(&paths.control).await.is_none());
        // The replacing attempt refuses with the donor named and asks to retry.
        let mut config = Config::private(paths.state.clone());
        config.identity = IDENTITY.to_owned();
        config.control_shutdown = true;
        match replace_once(&config).await.unwrap() {
            ReplaceOutcome::Retry { message } => {
                assert!(message.contains("effigy"), "names the donor: {message}");
                assert!(
                    message.contains("protocol 3"),
                    "names the old protocol: {message}"
                );
                assert!(
                    message.contains("waiting"),
                    "says the agent waits: {message}"
                );
            }
            ReplaceOutcome::Elected(_) => panic!("an old donor cannot be displaced"),
        }
        donor.abort();
        let _ = donor.await;
    }

    #[tokio::test]
    async fn replace_against_old_donor_keeps_retrying_instead_of_exiting() {
        let temp = tempfile::Builder::new()
            .prefix("gw-oldretry-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::new(temp.path().join("host"));
        let (_lock, donor) = pose_as_old_donor(&paths, "effigy", 3).await;
        let mut config = Config::private(paths.state.clone());
        config.identity = IDENTITY.to_owned();
        config.control_shutdown = true;
        // Past two backoff windows the agent must still be retrying inside
        // the process, not exited for KeepAlive to respawn.
        let outcome = tokio::time::timeout(Duration::from_secs(4), serve(config, true)).await;
        assert!(
            outcome.is_err(),
            "the agent keeps backing off while the old donor hosts"
        );
        donor.abort();
        let _ = donor.await;
    }

    #[tokio::test]
    async fn status_names_an_old_protocol_donor() {
        let temp = tempfile::Builder::new()
            .prefix("gw-oldstatus-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::new(temp.path().join("host"));
        let (_lock, donor) = pose_as_old_donor(&paths, "effigy", 3).await;
        // The human status names the old donor through the probe instead of
        // failing on the incompatible handshake.
        let mut out = Vec::new();
        fixture_command(&paths, "status", &[], false, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("effigy"), "names the donor: {text}");
        assert!(
            text.contains("protocol 3"),
            "names the old protocol: {text}"
        );
        donor.abort();
        let _ = donor.await;
    }

    #[tokio::test]
    async fn start_replace_reclaims_a_foreign_identity_host() {
        use barge_gateway::{elect, Election};
        // Oxide's scratch path can exceed the Unix socket address limit.
        let temp = tempfile::Builder::new()
            .prefix("gw-takeover-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::new(temp.path().join("host"));
        // A foreign tool hosts first with its own identity.
        let mut donor_config = Config::private(paths.state.clone());
        donor_config.identity = "effigy".to_owned();
        donor_config.control_shutdown = true;
        let Election::Host(donor) = elect(donor_config).await.unwrap() else {
            panic!("fixture donor failed to elect");
        };
        let donor_task = tokio::spawn(donor.serve(std::future::pending()));
        while !paths.control.exists() {
            tokio::task::yield_now().await;
        }
        let mut donor_client = Client::connect(&paths.control).await.unwrap();
        assert_eq!(donor_client.status().await.unwrap().identity, "effigy");
        drop(donor_client);
        // The agent's start path takes over through the transactional handoff.
        let successor = fixture_command(&paths, "start", &["--replace"], false, std::io::sink());
        let commands = async {
            // The handoff keeps the same control socket; poll until Barge hosts.
            let successor_id = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(mut client) = Client::connect(&paths.control).await {
                        if let Ok(status) = client.status().await {
                            if status.identity == IDENTITY {
                                return status.identity;
                            }
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("barge took over the foreign host");
            assert_eq!(successor_id, IDENTITY);
            // The successor serves routes under Barge ownership.
            let mut added = Vec::new();
            fixture_command(
                &paths,
                "add",
                &["alias.test", "127.0.0.1:3000", "test-tool", "test-claim"],
                true,
                &mut added,
            )
            .await?;
            let routes = Client::connect(&paths.control)
                .await
                .unwrap()
                .list()
                .await
                .unwrap();
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0].route.owner.tool, "test-tool");
            // Stop the successor; the donor must already have handed off.
            let mut stopped = Vec::new();
            fixture_command(&paths, "stop", &[], true, &mut stopped).await?;
            Ok::<_, crate::Error>(())
        };
        let ((), ()) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::try_join!(successor, commands)
        })
        .await
        .expect("takeover finished")
        .unwrap();
        // The donor's serve future resolves once the handoff commits.
        tokio::time::timeout(Duration::from_secs(5), donor_task)
            .await
            .expect("donor drained after handoff")
            .unwrap();
        assert!(!paths.control.exists());
    }

    async fn send_handoff_fds(stream: &tokio::net::UnixStream, fds: &[std::os::unix::io::RawFd]) {
        use std::os::unix::io::AsRawFd;

        stream
            .async_io(tokio::io::Interest::WRITABLE, || {
                let mut byte = *b"D";
                let mut iov = libc::iovec {
                    iov_base: byte.as_mut_ptr().cast(),
                    iov_len: 1,
                };
                let fds_bytes = std::mem::size_of_val(fds);
                // SAFETY: CMSG_SPACE computes the ancillary buffer size for
                // `fds_bytes` payload bytes with no side effects.
                let space = unsafe { libc::CMSG_SPACE(fds_bytes.try_into().unwrap()) } as usize;
                let mut control = vec![0u8; space];
                // SAFETY: msghdr is zero-initialized before populating valid
                // pointers to `iov` and `control` for the duration of sendmsg.
                let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
                msg.msg_iov = &raw mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = space.try_into().unwrap();
                // SAFETY: `msg` points to the properly sized `control` buffer,
                // and `fds` are open descriptors copied into the cmsg payload.
                let sent = unsafe {
                    let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
                    assert!(!cmsg.is_null());
                    (*cmsg).cmsg_level = libc::SOL_SOCKET;
                    (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                    (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes.try_into().unwrap()) as _;
                    std::ptr::copy_nonoverlapping(
                        fds.as_ptr().cast::<u8>(),
                        libc::CMSG_DATA(cmsg),
                        fds_bytes,
                    );
                    libc::sendmsg(stream.as_raw_fd(), &raw const msg, 0)
                };
                if sent == 1 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn start_replace_retries_through_transient_handoff_failure_and_succeeds() {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        use std::os::unix::io::AsRawFd;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let temp = tempfile::Builder::new()
            .prefix("gw-retry-handoff-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = Paths::new(temp.path().join("host"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&paths.state)
            .unwrap();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&paths.lock)
            .unwrap();
        // SAFETY: flock takes this test's open lock descriptor with LOCK_EX.
        let held = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) };
        assert_eq!(held, 0);
        let control = tokio::net::UnixListener::bind(&paths.control).unwrap();
        std::fs::set_permissions(&paths.control, std::fs::Permissions::from_mode(0o600)).unwrap();
        let dns = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let https = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

        let donor = tokio::spawn(async move {
            async fn read_frame(stream: &mut tokio::net::UnixStream) -> serde_json::Value {
                let mut len = [0u8; 4];
                stream.read_exact(&mut len).await.unwrap();
                let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
                stream.read_exact(&mut buf).await.unwrap();
                serde_json::from_slice(&buf).unwrap()
            }
            async fn write_frame(stream: &mut tokio::net::UnixStream, value: serde_json::Value) {
                let bytes = serde_json::to_vec(&value).unwrap();
                stream
                    .write_all(&(bytes.len() as u32).to_be_bytes())
                    .await
                    .unwrap();
                stream.write_all(&bytes).await.unwrap();
            }

            let mut attempt = 0;
            while attempt < 2 {
                let (mut stream, _) = control.accept().await.unwrap();
                let hello = read_frame(&mut stream).await;
                if !hello["replace"].as_bool().unwrap_or(false) {
                    write_frame(
                        &mut stream,
                        serde_json::json!({
                            "version": barge_gateway::PROTOCOL_VERSION,
                            "identity": "effigy"
                        }),
                    )
                    .await;
                    continue;
                }
                attempt += 1;
                write_frame(
                    &mut stream,
                    serde_json::json!({
                        "version": barge_gateway::PROTOCOL_VERSION,
                        "replace": true,
                        "identity": "effigy"
                    }),
                )
                .await;
                write_frame(&mut stream, serde_json::json!([])).await;
                send_handoff_fds(
                    &stream,
                    &[
                        lock.as_raw_fd(),
                        control.as_raw_fd(),
                        dns.as_raw_fd(),
                        http.as_raw_fd(),
                        https.as_raw_fd(),
                    ],
                )
                .await;
                assert_eq!(stream.read_u8().await.unwrap(), b'A');
                // Refuse to commit on attempt 1 so `--replace` hits
                // HandoffError::NotCommitted, backs off, and commits on attempt 2.
                let reply = if attempt == 1 { b'N' } else { b'C' };
                stream.write_u8(reply).await.unwrap();
            }
        });

        let successor = fixture_command(&paths, "start", &["--replace"], false, std::io::sink());
        let commands = async {
            let status = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(mut client) = Client::connect(&paths.control).await {
                        if let Ok(status) = client.status().await {
                            if status.identity == IDENTITY {
                                return status;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("barge retried through transient handoff failure and took over");
            assert_eq!(status.identity, IDENTITY);
            let mut stopped = Vec::new();
            fixture_command(&paths, "stop", &[], true, &mut stopped).await?;
            Ok::<_, crate::Error>(())
        };
        let ((), ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(successor, commands)
        })
        .await
        .expect("retryable handoff takeover finished")
        .unwrap();
        donor.await.unwrap();
        assert!(!paths.control.exists());
    }

    #[test]
    fn register_accepts_checkout_and_lease() {
        let args = [
            "app.test",
            "localhost:3000",
            "tool",
            "claim",
            "--checkout",
            "/project",
            "--lease",
            "5m",
        ]
        .map(str::to_owned);
        let route = parse_route(&args).unwrap();
        assert_eq!(route.owner.checkout, Some(PathBuf::from("/project")));
        assert_eq!(route.lease, Some(Duration::from_secs(300)));
        assert!(parse_route(
            &[
                "app.test",
                "localhost:3000",
                "tool",
                "claim",
                "--lease",
                "0s"
            ]
            .map(str::to_owned)
        )
        .is_err());
    }

    #[test]
    fn production_gateway_and_storage_agree_on_account_state() {
        const CHILD: &str = "BARGE_TEST_GATEWAY_STATE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let gateway = paths().unwrap();
            let barge = barge::Barge::open_read_only().unwrap();
            assert_eq!(gateway.state, barge.state_dir().join("gateway"));
            assert!(!gateway.state.exists());
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&runtime)
            .unwrap();
        let xdg = tmp.path().join("xdg");
        for (home, xdg_state, explicit) in [
            (tmp.path(), Path::new(""), Path::new("")),
            (tmp.path(), &xdg, Path::new("")),
            (Path::new(""), &xdg, tmp.path()),
        ] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gateway::tests::production_gateway_and_storage_agree_on_account_state",
                ])
                .env(CHILD, "1")
                .env("HOME", home)
                .env("XDG_STATE_HOME", xdg_state)
                .env("XDG_RUNTIME_DIR", &runtime)
                .env("BARGE_STATE_DIR", explicit)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }
}
