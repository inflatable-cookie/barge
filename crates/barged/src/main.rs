//! `barged`: parse the config path, build the real seams, serve, or manage
//! local pairing approvals and paired clients.
//!
//! The binary holds nothing but wiring; every mechanic is in the library so the
//! tests can replace each seam (docs/knowledge/machines.md, "Protocol and
//! trust").

use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc};

use barged::{
    run_presence_helper, Clock, Config, Daemon, DaemonState, Error, NetworkLookup, PowerController,
    Result, Serving, SystemClock, SystemNetworkLookup,
};

mod pair_cli;

/// Cleared by the SIGTERM handler; `serve` returns once it reads false.
static RUNNING: AtomicBool = AtomicBool::new(true);
/// Pipe write end signaled by SIGTERM/SIGINT during `barged presence`.
static PRESENCE_STOP_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn stop_on_signal(_: libc::c_int) {
    RUNNING.store(false, Ordering::SeqCst);
}

extern "C" fn stop_presence_on_signal(_: libc::c_int) {
    let fd = PRESENCE_STOP_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `fd` is a valid non-blocking pipe write descriptor registered
        // before installing the handler, and `write(2)` is async-signal-safe.
        unsafe {
            libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
        }
    }
}

/// Where a system install puts the config; `--config` overrides it. The
/// daemon itself reads only this path; the local subcommands (`pair`,
/// `clients`) try the per-user config first (see [`local_config_candidates`]).
const DEFAULT_CONFIG: &str = "/etc/barged/config.json";

const USAGE: &str = "\
usage:
  barged [--config PATH]
  barged --version
  barged presence --output PATH
  barged pair [--config PATH | --socket PATH]
  barged pair --approve [--config PATH | --socket PATH] [--request ID] [--deny] [--yes]
  barged clients list [--config PATH]
  barged clients remove <client-id> [--config PATH]";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.first().map(String::as_str) == Some(barged::runs::exec::EXEC_WAIT_SUBCOMMAND) {
        return barged::runs::exec::run_exec_wait_cli(&arguments[1..]);
    }
    if arguments.first().map(String::as_str)
        == Some(barged::runs::git_credentials::GIT_CREDENTIAL_SUBCOMMAND)
    {
        return barged::runs::git_credentials::run_git_credential_cli(&arguments[1..]);
    }
    match run(&arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("barged: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: &[String]) -> Result<()> {
    match arguments.first().map(String::as_str) {
        Some("presence") => return run_presence(&arguments[1..]),
        Some("pair") => return pair_cli::run(&arguments[1..]),
        Some("clients") => return run_clients(&arguments[1..]),
        Some("--help" | "-h") => {
            println!(
                "{USAGE}\n\n\
                 pair asks about waiting pairing requests, and waits for one if there is none\n\
                 default config: {DEFAULT_CONFIG}\n\
                 local subcommands (pair, clients) without --config try the per-user \
                 config (~/.config/barged/config.json) first, then {DEFAULT_CONFIG}\n\
                 pair also tries the managed Linux control socket \
                 /run/barge-control/control.sock when no config is found"
            );
            return Ok(());
        }
        Some("--version") => {
            println!(
                "barged {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("BARGE_BUILD_COMMIT")
            );
            return Ok(());
        }
        _ => {}
    }

    let config_path = parse_config_only(arguments)?;
    #[cfg(target_os = "linux")]
    barged::disable_dumping()
        .map_err(|error| Error::new(format!("cannot make barged non-dumpable: {error}")))?;
    let config = Config::load(&config_path)?;
    // Record this daemon's identity before any inhibitor lock exists, so the
    // presence helper never reads the first lock as user activity. Failing to
    // record it only leaves the helper's reading as it was before.
    #[cfg(target_os = "linux")]
    {
        if let Err(error) = barged::daemon_identity::publish(&config.resolved_state_dir()) {
            eprintln!("barged: warning: presence cannot tell barged's own locks apart: {error}");
        }
    }
    if cfg!(not(target_os = "linux")) && config.runs.enabled && config.runs.image.is_some() {
        return Err(Error::new(
            "runs.image requires Linux; remove it for native managed runs",
        ));
    }
    if cfg!(not(target_os = "linux")) && config.runs.enabled && !config.runs.images.is_empty() {
        return Err(Error::new(
            "runs.images requires Linux; remove it for native managed runs",
        ));
    }
    if config.listen.ip().is_unspecified() {
        eprintln!("barged: warning: listening on all interfaces");
    }
    let clock = Arc::new(SystemClock);
    let controller = PowerController::new(Arc::new(platform_power()), clock.clone());
    let peers = Arc::new(platform_lookup(&config));
    let network = Arc::new(SystemNetworkLookup);
    let daemon =
        Daemon::new(&config, controller.clone(), peers, clock)?.with_network(network.clone());
    daemon.validate_startup()?;
    // Hand idle suspend back to the desktop once the last keep-awake lock
    // drops (Linux only; a no-op on macOS).
    daemon.start_idle_suspend();
    let listeners = daemon.bind_all()?;
    let bound_addr = listeners
        .first()
        .and_then(|l| l.local_addr().ok())
        .unwrap_or_else(|| daemon.listen());
    if let Some(warning) = interface_warning(&*network, bound_addr.ip()) {
        eprintln!("{warning}");
    }
    let countdown = controller
        .start()
        .map_err(|error| Error::new(format!("cannot start the countdown thread: {error}")))?;
    match config.serving() {
        Serving::Lan => eprintln!(
            "barged: listening on {} in LAN mode (id {})",
            bound_addr,
            daemon.state_store().machine_id()
        ),
        Serving::Both => eprintln!(
            "barged: listening on {} for LAN clients (id {}); the tailnet listener follows when tailscale is up",
            bound_addr,
            daemon.state_store().machine_id()
        ),
        Serving::Tailnet => eprintln!(
            "barged: listening on {} for {} allowlisted node(s)",
            bound_addr,
            config.allowed_nodes.len()
        ),
    }
    for (signal, name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGINT, "SIGINT")] {
        // SAFETY: the handler only stores to a lock-free atomic flag.
        if unsafe { libc::signal(signal, stop_on_signal as *const () as libc::sighandler_t) }
            == libc::SIG_ERR
        {
            controller.stop();
            let _ = countdown.join();
            return Err(Error::new(format!("cannot install {name} handler")));
        }
    }
    let outcome = daemon.serve_all(listeners, &RUNNING);
    controller.stop();
    if countdown.join().is_err() {
        eprintln!("barged: the countdown thread panicked");
    }
    outcome
}

fn interface_warning(lookup: &dyn NetworkLookup, address: IpAddr) -> Option<String> {
    if address.is_loopback() || address.is_unspecified() {
        return None;
    }

    let info = lookup.interface_for(address);
    if let Some(error) = info.lookup_error {
        return Some(format!(
            "barged: warning: cannot read interface details for bound address {address}: {error}; a sandboxed unit needs AF_NETLINK to read interface details"
        ));
    }
    if !info.interface_found {
        return Some(format!(
            "barged: warning: cannot find an interface for bound address {address}"
        ));
    }
    if !address.is_ipv4() || !info.broadcast_capable {
        return None;
    }

    let missing = [
        (info.mac.is_none(), "MAC"),
        (info.broadcast.is_none(), "broadcast"),
    ]
    .into_iter()
    .filter_map(|(is_missing, label)| is_missing.then_some(label))
    .collect::<Vec<_>>();
    if missing.is_empty() {
        return None;
    }

    Some(format!(
        "barged: warning: cannot determine {} for bound address {address}; a sandboxed unit needs AF_NETLINK to read interface details",
        missing.join(" or ")
    ))
}

fn run_presence(arguments: &[String]) -> Result<()> {
    let mut output: Option<PathBuf> = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--output" => {
                index += 1;
                let path = arguments
                    .get(index)
                    .ok_or_else(|| Error::new("--output needs a path"))?;
                output = Some(PathBuf::from(path));
            }
            "--help" | "-h" => {
                println!("usage: barged presence --output PATH");
                return Ok(());
            }
            other => {
                return Err(Error::new(format!(
                    "unknown presence option {other:?}; usage: barged presence --output PATH"
                )));
            }
        }
        index += 1;
    }
    let output = output.ok_or_else(|| Error::new("usage: barged presence --output PATH"))?;
    if output.as_os_str().is_empty()
        || output.to_string_lossy().trim().is_empty()
        || output.file_name().is_none()
    {
        return Err(Error::new("--output must name a file path"));
    }

    let (stop_tx, stop_rx) = mpsc::channel();
    let _signal_pipe = install_presence_signal_pipe(stop_tx)?;
    run_presence_helper(&output, stop_rx)
}

struct PresenceSignalPipe {
    read_fd: i32,
    write_fd: i32,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PresenceSignalPipe {
    fn drop(&mut self) {
        PRESENCE_STOP_FD.store(-1, Ordering::SeqCst);
        let byte: u8 = 1;
        // SAFETY: `write_fd` is still open until joined below; writing wakes the
        // reader thread so it exits cleanly before descriptors are closed.
        unsafe {
            libc::write(self.write_fd, (&raw const byte).cast::<libc::c_void>(), 1);
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        // SAFETY: the reader thread has exited, so neither descriptor is in use.
        unsafe {
            libc::close(self.write_fd);
            libc::close(self.read_fd);
        }
    }
}

fn install_presence_signal_pipe(stop_tx: mpsc::Sender<()>) -> Result<PresenceSignalPipe> {
    let mut fds = [-1_i32; 2];
    // SAFETY: `fds` is a writable 2-element array for `pipe(2)`.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(Error::new(format!(
            "cannot create signal pipe: {}",
            io::Error::last_os_error()
        )));
    }
    let read_fd = fds[0];
    let write_fd = fds[1];
    // SAFETY: `write_fd` is a valid pipe descriptor; setting O_NONBLOCK keeps
    // signal-handler writes non-blocking.
    let flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
    if flags >= 0 {
        // SAFETY: `flags` came from `F_GETFL` on `write_fd`.
        unsafe { libc::fcntl(write_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
    PRESENCE_STOP_FD.store(write_fd, Ordering::SeqCst);

    // SAFETY: `stop_presence_on_signal` only loads an atomic fd and calls async-signal-safe `write`.
    let sig_err = unsafe {
        libc::signal(
            libc::SIGTERM,
            stop_presence_on_signal as *const () as libc::sighandler_t,
        ) == libc::SIG_ERR
            || libc::signal(
                libc::SIGINT,
                stop_presence_on_signal as *const () as libc::sighandler_t,
            ) == libc::SIG_ERR
    };
    if sig_err {
        PRESENCE_STOP_FD.store(-1, Ordering::SeqCst);
        // SAFETY: `read_fd` and `write_fd` are open pipe descriptors being cleaned up on failure.
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        return Err(Error::new("cannot install SIGTERM/SIGINT handler"));
    }

    let reader = match std::thread::Builder::new()
        .name("barged-presence-signal".to_string())
        .spawn(move || {
            let mut buf = [0_u8; 16];
            // SAFETY: `read_fd` stays open until `PresenceSignalPipe` joins this thread in `Drop`.
            let _ =
                unsafe { libc::read(read_fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            let _ = stop_tx.send(());
        }) {
        Ok(reader) => reader,
        Err(e) => {
            PRESENCE_STOP_FD.store(-1, Ordering::SeqCst);
            // SAFETY: `read_fd` and `write_fd` are open pipe descriptors being cleaned up on failure.
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
            return Err(Error::new(format!("cannot start signal watcher: {e}")));
        }
    };

    Ok(PresenceSignalPipe {
        read_fd,
        write_fd,
        reader: Some(reader),
    })
}

fn parse_config_only(arguments: &[String]) -> Result<PathBuf> {
    Ok(parse_optional_config(arguments)?.unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG)))
}

fn parse_optional_config(arguments: &[String]) -> Result<Option<PathBuf>> {
    let mut config_path = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--config" => {
                index += 1;
                let path = arguments
                    .get(index)
                    .ok_or_else(|| Error::new("--config needs a path"))?;
                config_path = Some(PathBuf::from(path));
            }
            other => {
                return Err(Error::new(format!("unknown argument {other:?}\n\n{USAGE}")));
            }
        }
        index += 1;
    }
    Ok(config_path)
}

/// The per-user config a local subcommand tries first: `barged/config.json`
/// under `$XDG_CONFIG_HOME` when it is set and absolute, else under
/// `$HOME/.config`. A relative `XDG_CONFIG_HOME` is ignored, as the XDG
/// basedir spec requires.
fn per_user_config_path(
    home: Option<&std::path::Path>,
    xdg_config_home: Option<&std::path::Path>,
) -> Option<PathBuf> {
    if let Some(dir) = xdg_config_home.filter(|dir| dir.is_absolute()) {
        return Some(dir.join("barged").join("config.json"));
    }
    let home = home.filter(|home| !home.as_os_str().is_empty())?;
    Some(home.join(".config").join("barged").join("config.json"))
}

/// Where a local subcommand (`pair`, `clients`) looks for a config without
/// `--config`: the per-user config first, then the system one.
fn local_config_candidates() -> Vec<PathBuf> {
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut candidates = Vec::new();
    if let Some(path) = per_user_config_path(home.as_deref(), xdg_config_home.as_deref()) {
        candidates.push(path);
    }
    candidates.push(PathBuf::from(DEFAULT_CONFIG));
    candidates
}

/// The config a local subcommand reads: the explicit `--config` when given,
/// else the first candidate that exists.
fn resolve_local_config(explicit: Option<PathBuf>) -> Result<PathBuf> {
    resolve_local_config_from(explicit, &local_config_candidates())
}

fn resolve_local_config_from(explicit: Option<PathBuf>, candidates: &[PathBuf]) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    for path in candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }
    let tried = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::new(format!(
        "no config found; tried {tried} (pass --config PATH to choose one)"
    )))
}

fn run_clients(arguments: &[String]) -> Result<()> {
    let Some(subcommand) = arguments.first().map(String::as_str) else {
        return Err(Error::new(
            "usage: barged clients list [--config PATH] | barged clients remove <id> [--config PATH]",
        ));
    };
    let rest = &arguments[1..];
    match subcommand {
        "list" => {
            let config_path = resolve_local_config(parse_optional_config(rest)?)?;
            let config = Config::load(&config_path)?;
            let state = open_state(&config)?;
            let clients = state.list_clients()?;
            if clients.is_empty() {
                println!("no paired clients");
            } else {
                for client in clients {
                    println!(
                        "{}: {} (paired {})",
                        client.id, client.name, client.paired_at_unix_ms
                    );
                }
            }
            Ok(())
        }
        "remove" => {
            let mut config_path: Option<PathBuf> = None;
            let mut target: Option<String> = None;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--config" => {
                        index += 1;
                        let path = rest
                            .get(index)
                            .ok_or_else(|| Error::new("--config needs a path"))?;
                        config_path = Some(PathBuf::from(path));
                    }
                    other if other.starts_with("--") => {
                        return Err(Error::new(format!("unknown option {other:?}")));
                    }
                    id => {
                        if target.is_some() {
                            return Err(Error::new("clients remove takes one <client-id>"));
                        }
                        target = Some(id.to_string());
                    }
                }
                index += 1;
            }
            let id = target
                .ok_or_else(|| Error::new("usage: barged clients remove <id> [--config PATH]"))?;
            let config_path = resolve_local_config(config_path)?;
            let config = Config::load(&config_path)?;
            let state = open_state(&config)?;
            if !state.remove_client(&id)? {
                return Err(Error::new(format!("client {id:?} is not paired")));
            }
            println!("removed client {id}");
            Ok(())
        }
        other => Err(Error::new(format!(
            "unknown clients subcommand {other:?}; use list or remove"
        ))),
    }
}

fn open_state(config: &Config) -> Result<DaemonState> {
    DaemonState::open(
        config.resolved_state_dir(),
        config.key_path().as_deref(),
        SystemClock.now_unix_ms(),
    )
}

#[cfg(target_os = "linux")]
fn platform_power() -> barged::Logind {
    barged::Logind::new()
}

#[cfg(not(target_os = "linux"))]
fn platform_power() -> barged::Unavailable {
    barged::Unavailable
}

#[cfg(unix)]
fn platform_lookup(config: &Config) -> barged::TailscaleLookup {
    barged::TailscaleLookup::new(config.tailnet_socket())
}

#[cfg(test)]
mod tests {
    use super::*;
    use barged::InterfaceInfo;
    use std::net::Ipv4Addr;

    struct FixedNetworkLookup(InterfaceInfo);

    impl NetworkLookup for FixedNetworkLookup {
        fn interface_for(&self, _ip: IpAddr) -> InterfaceInfo {
            self.0.clone()
        }
    }

    #[test]
    fn startup_warning_names_lookup_error_and_af_netlink_hint() {
        let lookup = FixedNetworkLookup(InterfaceInfo {
            lookup_error: Some("Permission denied (os error 13)".to_string()),
            ..InterfaceInfo::default()
        });

        let warning = interface_warning(&lookup, "192.0.2.10".parse().unwrap()).unwrap();
        assert!(warning.contains("192.0.2.10"), "{warning}");
        assert!(
            warning.contains("cannot read interface details"),
            "{warning}"
        );
        assert!(
            warning.contains("Permission denied (os error 13)"),
            "{warning}"
        );
        assert!(warning.contains("AF_NETLINK"), "{warning}");
    }

    #[test]
    fn startup_warning_names_missing_mac_without_an_os_error() {
        let lookup = FixedNetworkLookup(InterfaceInfo {
            interface_found: true,
            broadcast_capable: true,
            broadcast: Some(Ipv4Addr::BROADCAST),
            ..InterfaceInfo::default()
        });

        let warning = interface_warning(&lookup, "192.0.2.10".parse().unwrap()).unwrap();
        assert!(warning.contains("cannot determine MAC"), "{warning}");
        assert!(!warning.contains("os error"), "{warning}");
    }

    #[test]
    fn startup_warning_names_missing_broadcast_on_broadcast_interface() {
        let lookup = FixedNetworkLookup(InterfaceInfo {
            interface_found: true,
            broadcast_capable: true,
            mac: Some("02:00:00:00:00:01".to_string()),
            ..InterfaceInfo::default()
        });

        let warning = interface_warning(&lookup, "192.0.2.10".parse().unwrap()).unwrap();
        assert!(warning.contains("cannot determine broadcast"), "{warning}");
        assert!(warning.contains("AF_NETLINK"), "{warning}");
    }

    #[test]
    fn startup_warning_names_missing_interface_without_netlink_hint() {
        let lookup = FixedNetworkLookup(InterfaceInfo::default());

        let warning = interface_warning(&lookup, "192.0.2.10".parse().unwrap()).unwrap();
        assert!(warning.contains("cannot find an interface"), "{warning}");
        assert!(!warning.contains("AF_NETLINK"), "{warning}");
    }

    #[test]
    fn startup_warning_skips_non_broadcast_interfaces_and_ipv6() {
        let point_to_point = FixedNetworkLookup(InterfaceInfo {
            interface_found: true,
            mac: None,
            broadcast: None,
            ..InterfaceInfo::default()
        });
        assert_eq!(
            interface_warning(&point_to_point, "192.0.2.10".parse().unwrap()),
            None
        );

        let broadcast_interface = FixedNetworkLookup(InterfaceInfo {
            interface_found: true,
            broadcast_capable: true,
            ..InterfaceInfo::default()
        });
        assert_eq!(
            interface_warning(&broadcast_interface, "2001:db8::10".parse().unwrap()),
            None
        );
    }

    #[test]
    fn startup_warning_skips_loopback_and_complete_interface() {
        let lookup = FixedNetworkLookup(InterfaceInfo {
            interface_found: true,
            broadcast_capable: true,
            mac: Some("02:00:00:00:00:01".to_string()),
            broadcast: Some(Ipv4Addr::BROADCAST),
            ..InterfaceInfo::default()
        });

        assert_eq!(
            interface_warning(&lookup, IpAddr::V4(Ipv4Addr::LOCALHOST)),
            None
        );
        assert_eq!(
            interface_warning(&lookup, "192.0.2.10".parse().unwrap()),
            None
        );
    }

    #[test]
    fn per_user_config_path_uses_xdg_home_then_home_dot_config() {
        let home = std::path::Path::new("/home/alice");
        let xdg = std::path::Path::new("/xdg");
        assert_eq!(
            per_user_config_path(Some(home), Some(xdg)),
            Some(std::path::PathBuf::from("/xdg/barged/config.json"))
        );
        assert_eq!(
            per_user_config_path(Some(home), Some(std::path::Path::new("relative"))),
            Some(std::path::PathBuf::from(
                "/home/alice/.config/barged/config.json"
            )),
            "a relative XDG_CONFIG_HOME is ignored"
        );
        assert_eq!(
            per_user_config_path(Some(home), None),
            Some(std::path::PathBuf::from(
                "/home/alice/.config/barged/config.json"
            ))
        );
        assert_eq!(per_user_config_path(None, None), None);
    }

    #[test]
    fn local_config_resolution_prefers_the_per_user_file_and_names_every_path_tried() {
        let temp = barge::testing::TempDir::new("barged-cli-config").unwrap();
        let per_user = temp.folder("user").unwrap().join("config.json");
        let system = temp.folder("system").unwrap().join("config.json");
        let candidates = vec![per_user.clone(), system.clone()];

        let error = resolve_local_config_from(None, &candidates).unwrap_err();
        let tried = error.to_string();
        assert!(tried.contains(&per_user.display().to_string()), "{tried}");
        assert!(tried.contains(&system.display().to_string()), "{tried}");

        std::fs::write(&system, "{}").unwrap();
        assert_eq!(
            resolve_local_config_from(None, &candidates).unwrap(),
            system
        );

        std::fs::write(&per_user, "{}").unwrap();
        assert_eq!(
            resolve_local_config_from(None, &candidates).unwrap(),
            per_user,
            "the per-user config wins when both exist"
        );

        let explicit = temp.child("explicit.json");
        assert_eq!(
            resolve_local_config_from(Some(explicit.clone()), &candidates).unwrap(),
            explicit,
            "an explicit --config is used as given, even when it does not exist yet"
        );
    }
}
