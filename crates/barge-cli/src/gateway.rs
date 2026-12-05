use std::path::{Path, PathBuf};
use std::time::Duration;

use barge::{Error, ErrorKind, Result};
use barge_gateway::{
    elect, elect_replacing, Client, Config, Election, Mkcert, Owner, Paths, Route,
};
use serde_json::json;
use tokio::signal::unix::{signal, SignalKind};

use crate::output::document;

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
    runtime.block_on(dispatch(command, rest, json))
}

async fn dispatch(command: &str, rest: &[String], json: bool) -> Result<()> {
    match command {
        "install" | "uninstall" => {
            let installing = command == "install";
            let mut dry_run = false;
            let mut high_ports = false;
            for flag in rest {
                match flag.as_str() {
                    "--dry-run" if !dry_run => dry_run = true,
                    "--high-ports" if installing && cfg!(target_os = "linux") && !high_ports => {
                        high_ports = true
                    }
                    _ => return Err(usage()),
                }
            }
            install::run(installing, dry_run, high_ports, json).await
        }
        "serve" if !json => {
            let mut replace = false;
            let mut high_ports = false;
            for flag in rest {
                match flag.as_str() {
                    "--replace" if !replace => replace = true,
                    "--high-ports" if cfg!(target_os = "linux") && !high_ports => high_ports = true,
                    _ => return Err(usage()),
                }
            }
            serve(replace, high_ports).await
        }
        "status" if rest.is_empty() => {
            let status = client().await?.status().await.map_err(gateway_error)?;
            if json {
                document("barge.gateway.status/1", vec![("status", json!(status))])
            } else {
                println!(
                    "{} (PID {}) serves DNS {} and HTTP(S) {} / {} · {} routes",
                    status.identity,
                    status.pid,
                    status.endpoints.dns,
                    status.endpoints.http,
                    status.endpoints.https,
                    status.stats.routes
                );
                Ok(())
            }
        }
        "routes" if rest.is_empty() => {
            let routes = client().await?.list().await.map_err(gateway_error)?;
            if json {
                document("barge.gateway.routes/1", vec![("routes", json!(routes))])
            } else {
                for entry in routes {
                    println!(
                        "{} → {} ({})",
                        entry.route.name, entry.route.upstream, entry.route.owner.tool
                    );
                }
                Ok(())
            }
        }
        "register" => {
            let (args, tls) = match rest.split_last() {
                Some((flag, args)) if flag == "--tls" => (args, true),
                _ => (rest, false),
            };
            let [name, upstream, tool, token] = args else {
                return Err(usage());
            };
            let mut route = Route::new(name, upstream, Owner::new(tool, token));
            route.tls = tls;
            let entry = client()
                .await?
                .register(route)
                .await
                .map_err(gateway_error)?;
            if json {
                document("barge.gateway.register/1", vec![("route", json!(entry))])
            } else {
                println!("Registered {} → {}", entry.route.name, entry.route.upstream);
                Ok(())
            }
        }
        "unregister" => {
            let [name, tool, token] = rest else {
                return Err(usage());
            };
            let removed = client()
                .await?
                .unregister(name, &Owner::new(tool, token))
                .await
                .map_err(gateway_error)?;
            if json {
                document(
                    "barge.gateway.unregister/1",
                    vec![("name", json!(name)), ("removed", json!(removed))],
                )
            } else {
                println!(
                    "{}",
                    if removed {
                        format!("Removed {name}")
                    } else {
                        format!("{name} was already absent")
                    }
                );
                Ok(())
            }
        }
        _ => Err(usage()),
    }
}

fn usage() -> Error {
    Error::usage("usage: barge gateway <serve|install|uninstall|status|routes|register|unregister>; see barge gateway --help")
}

fn paths() -> Result<Paths> {
    let mut paths = Paths::production().map_err(gateway_error)?;
    paths.state = barge::Barge::open_read_only()?.state_dir().join("gateway");
    Ok(paths)
}

async fn client() -> Result<Client> {
    Client::connect(paths()?.control)
        .await
        .map_err(gateway_error)
}

fn issuer(state: &Path, program: impl Into<PathBuf>) -> Mkcert {
    Mkcert::new(program).with_ca_root(state.join("ca"))
}

fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .try_init();
}

async fn serve(replace: bool, high_ports: bool) -> Result<()> {
    init_logging();
    let paths = paths()?;
    let mkcert = std::env::var_os("BARGE_GATEWAY_MKCERT")
        .map_or_else(|| PathBuf::from("mkcert"), PathBuf::from);
    let issuer = issuer(&paths.state, mkcert);
    let mut config = Config::new(paths).with_issuer(issuer);
    config.identity = IDENTITY.to_owned();
    #[cfg(target_os = "macos")]
    {
        config.use_bind_broker = true;
    }
    if high_ports {
        config = config.with_high_ports();
    }
    let mut terminate = signal(SignalKind::terminate()).map_err(io_error)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(io_error)?;
    let result = if replace {
        elect_replacing(config).await
    } else {
        elect(config).await
    }
    .map_err(gateway_error)?;
    let Election::Host(host) = result else {
        return Err(Error::refused(
            "a gateway is already running; use gateway status or explicit gateway serve --replace",
        ));
    };
    eprintln!("Barge gateway listening at {}", host.endpoints().https);
    host.serve(async {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
    .await;
    Ok(())
}

async fn installed_status(control: &Path) -> Result<Option<barge_gateway::Status>> {
    let status = tokio::time::timeout(Duration::from_secs(2), async {
        Client::connect(control).await?.status().await
    })
    .await
    .map_err(|_| Error::refused("the existing gateway did not answer a status request"))?;
    match status {
        Ok(status) if status.identity == IDENTITY => Ok(Some(status)),
        Ok(status) => Err(Error::refused(format!(
            "gateway {} (PID {}) is already running",
            status.identity, status.pid
        ))),
        Err(barge_gateway::Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(gateway_error(error)),
    }
}

fn io_error(error: std::io::Error) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

fn gateway_error(error: barge_gateway::Error) -> Error {
    use barge_gateway::Error as Gateway;
    let kind = match &error {
        Gateway::Invalid(_) => ErrorKind::Usage,
        Gateway::Conflict { .. } | Gateway::Incompatible { .. } | Gateway::Bind { .. } => {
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
