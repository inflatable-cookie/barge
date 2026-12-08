use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use barge::{Error, Result};
#[cfg(target_os = "macos")]
use barge_gateway::setup::ElevatedStep;
use barge_gateway::setup::{
    Command, ManagedFile, Resolver, DNS_PORT, FALLBACK_HTTPS_PORT, FALLBACK_HTTP_PORT, MANAGED,
};
use barge_gateway::{Probe, Status};

use super::{exists, io_error, refusal, Installation, Layout, Step};

#[cfg(target_os = "macos")]
pub(super) const RESOLVER: Resolver = Resolver::Macos;
#[cfg(target_os = "linux")]
pub(super) const RESOLVER: Resolver = Resolver::SystemdResolved;

#[cfg(target_os = "macos")]
pub(super) const PAYLOAD_DIR: &str = "/Library/PrivilegedHelperTools/dev.barge.gateway";
#[cfg(target_os = "linux")]
pub(super) const PAYLOAD_DIR: &str = "/usr/local/libexec/barge-gateway";

#[cfg(target_os = "macos")]
pub(super) const USER_LABEL: &str = "dev.barge.gateway";
#[cfg(target_os = "macos")]
const LAUNCHCTL: &str = "/bin/launchctl";
#[cfg(target_os = "linux")]
const UNIT: &str = "barge-gateway.service";
#[cfg(target_os = "linux")]
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const EFFIGY_BROKER: &str = "dev.effigy.gateway.bind-broker";
const EFFIGY_UNIT: &str = "effigy-gateway.service";

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Jobs {
    pub(super) user: bool,
    #[cfg(target_os = "macos")]
    pub(super) broker: bool,
}

pub(super) fn service_dir(home: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    return Ok(home.join("Library/LaunchAgents"));
    #[cfg(target_os = "linux")]
    {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join(".config"), PathBuf::from);
        if !config.is_absolute() {
            return Err(Error::refused(
                "XDG_CONFIG_HOME needs to be an absolute directory",
            ));
        }
        Ok(config.join("systemd/user"))
    }
}

pub(super) fn service(layout: &Layout, installed: &Installation) -> Result<ManagedFile> {
    #[cfg(target_os = "macos")]
    {
        use barge_gateway::setup::plist_path;
        let state = plist_path(
            layout
                .state
                .parent()
                .ok_or_else(|| Error::refused("missing Barge state parent"))?,
        )
        .map_err(io_error)?;
        let executable = plist_path(&installed.executable).map_err(io_error)?;
        let mkcert = plist_path(&installed.mkcert).map_err(io_error)?;
        Ok(ManagedFile {
            path: installed.service_dir.join(format!("{USER_LABEL}.plist")),
            contents: format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- {MANAGED} -->\n\
                <plist version=\"1.0\"><dict><key>Label</key><string>{USER_LABEL}</string>\n\
                <key>ProgramArguments</key><array><string>{executable}</string><string>gateway</string><string>start</string><string>--replace</string></array>\n\
                <key>EnvironmentVariables</key><dict><key>BARGE_STATE_DIR</key><string>{state}</string>\n\
                <key>BARGE_GATEWAY_MKCERT</key><string>{mkcert}</string></dict>\n\
                <key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
                </dict></plist>\n"
            ),
        })
    }
    #[cfg(target_os = "linux")]
    {
        let executable = if installed.high_ports {
            installed.executable.clone()
        } else {
            layout.system(PAYLOAD_DIR).join("barge")
        };
        let executable = systemd_value(&executable)?;
        let mkcert = systemd_value(&installed.mkcert)?;
        let state = systemd_value(
            layout
                .state
                .parent()
                .ok_or_else(|| Error::refused("missing Barge state parent"))?,
        )?;
        let ports = if installed.high_ports {
            " --high-ports"
        } else {
            ""
        };
        Ok(ManagedFile {
            path: installed.service_dir.join(UNIT),
            contents: format!("# {MANAGED}\n[Unit]\nDescription=Barge local gateway\n\n\
                [Service]\nType=exec\nEnvironment=\"BARGE_STATE_DIR={state}\"\n\
                Environment=\"BARGE_GATEWAY_MKCERT={mkcert}\"\nExecStart=\"{executable}\" gateway start --replace{ports}\n\
                Restart=on-failure\nRestartSec=1\n\n[Install]\nWantedBy=default.target\n"),
        })
    }
}

#[cfg(target_os = "linux")]
fn systemd_value(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|text| {
            path.is_absolute()
                && !text
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '"' | '\\' | '$' | '%'))
        })
        .ok_or_else(|| Error::refused(format!("systemd unit cannot name path {}", path.display())))
}

pub(super) fn jobs(_layout: &Layout, _installed: &Installation) -> Result<Jobs> {
    #[cfg(target_os = "macos")]
    return Ok(Jobs {
        user: loaded(&format!("gui/{}/{USER_LABEL}", _installed.uid))?,
        broker: loaded(&format!("system/{}", barge_gateway::bind_broker::LABEL))?,
    });
    #[cfg(target_os = "linux")]
    // An inactive unit can still be loaded from disk; the file check owns
    // that case. "active" also catches a service whose file disappeared.
    return Ok(Jobs {
        user: status(&Command::new(SYSTEMCTL, ["--user", "is-active", UNIT]))?
            .status
            .success(),
    });
}

#[cfg(target_os = "macos")]
fn loaded(job: &str) -> Result<bool> {
    Ok(status(&Command::new(LAUNCHCTL, ["print", job]))?
        .status
        .success())
}

pub(super) fn broker(
    _layout: &Layout,
    _installed: &Installation,
    _install: bool,
    _jobs: Jobs,
    _inspect: bool,
    _steps: &mut Vec<Step>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use barge_gateway::bind_broker::{launch_daemon, LABEL, PLIST_PATH, SOCKET_PATH};
        let file = ManagedFile {
            path: _layout.system(PLIST_PATH),
            contents: launch_daemon(
                &_layout.system(PAYLOAD_DIR).join("barge"),
                _installed.uid,
                _installed.gid,
            )
            .map_err(io_error)?,
        };
        let present = _inspect && file.present().map_err(refusal)?;
        if _jobs.broker && !present {
            return Err(Error::refused(format!(
                "launchd already has a job named {LABEL} without the expected {}",
                file.path.display()
            )));
        }
        let path = path_text(&file.path)?.to_owned();
        let root = |command| Step::Root(ElevatedStep::Run(command));
        if _install {
            if !present {
                _steps.push(Step::Root(ElevatedStep::Create(file)));
            }
            if !_jobs.broker {
                _steps.push(root(Command::new(
                    LAUNCHCTL,
                    ["bootstrap", "system", &path],
                )));
            }
        } else {
            if _jobs.broker {
                _steps.push(root(Command::new(
                    LAUNCHCTL,
                    ["bootout", &format!("system/{LABEL}")],
                )));
            }
            let socket = _layout.system(SOCKET_PATH);
            if exists(&socket)? {
                _steps.push(Step::RemoveBrokerSocket(socket));
            }
            if present {
                _steps.push(Step::Root(ElevatedStep::Remove(file)));
            }
        }
    }
    Ok(())
}

pub(super) fn user_job(
    _installed: &Installation,
    service: &ManagedFile,
    install: bool,
    jobs: Jobs,
    steps: &mut Vec<Step>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let domain = format!("gui/{}", _installed.uid);
        let job = format!("{domain}/{USER_LABEL}");
        if install && jobs.user {
            // Re-bootstrap rather than only kickstarting: replacing the CLI
            // binary changes its ad-hoc cdhash, and launchd can refuse the
            // cached launch constraint with OS_REASON_CODESIGNING until the
            // job is reloaded. Unloading first also clears any throttle from
            // earlier failures, so a reinstall picks up the fresh executable.
            steps.push(Step::UserCommand(Command::new(
                LAUNCHCTL,
                ["bootout", &job],
            )));
        }
        if install {
            steps.push(Step::UserCommand(Command::new(
                LAUNCHCTL,
                ["bootstrap", &domain, path_text(&service.path)?],
            )));
            // Restart the loaded job even when it is already running or
            // launchd throttled it after earlier failures, so a reinstall
            // picks up the freshly installed executable.
            steps.push(Step::UserCommand(Command::new(
                LAUNCHCTL,
                ["kickstart", "-k", &job],
            )));
        } else if jobs.user {
            steps.push(Step::UserCommand(Command::new(
                LAUNCHCTL,
                ["bootout", &job],
            )));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if install {
            steps.push(Step::UserCommand(Command::new(
                SYSTEMCTL,
                ["--user", "daemon-reload"],
            )));
            steps.push(Step::UserCommand(Command::new(
                SYSTEMCTL,
                ["--user", "enable", "--now", UNIT],
            )));
        } else if service_present_for_remove(service)? || jobs.user {
            steps.push(Step::UserCommand(Command::new(
                SYSTEMCTL,
                ["--user", "disable", "--now", UNIT],
            )));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn service_present_for_remove(service: &ManagedFile) -> Result<bool> {
    match service.present() {
        Ok(present) => Ok(present),
        // A stale managed file (for example the pre-`--replace` unit) still
        // disables the unit on uninstall instead of refusing.
        Err(_) if is_managed(service) => Ok(true),
        Err(error) => Err(refusal(error)),
    }
}

#[cfg(target_os = "linux")]
fn is_managed(service: &ManagedFile) -> bool {
    std::fs::read_to_string(&service.path).is_ok_and(|contents| contents.contains(MANAGED))
}

pub(super) fn user_cleanup(_steps: &mut Vec<Step>) {
    #[cfg(target_os = "linux")]
    _steps.push(Step::UserCommand(Command::new(
        SYSTEMCTL,
        ["--user", "daemon-reload"],
    )));
}

pub(super) fn legacy_conflict(layout: &Layout) -> Result<()> {
    let launch_daemons = layout.system("/Library/LaunchDaemons");
    match std::fs::read_dir(&launch_daemons) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(io_error)?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(EFFIGY_BROKER) && name.ends_with(".plist"))
                {
                    return Err(migration(entry.path().display()));
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    for parent in [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/local/lib/systemd/system",
        "/usr/lib/systemd/system",
        "/lib/systemd/system",
        "/etc/systemd/user",
        "/run/systemd/user",
        "/usr/local/lib/systemd/user",
        "/usr/lib/systemd/user",
        "/lib/systemd/user",
    ] {
        let file = layout.system(parent).join(EFFIGY_UNIT);
        if exists(&file)? {
            return Err(migration(file.display()));
        }
    }
    let home = super::absolute_env("HOME")?;
    let user_unit = service_dir(&home)?.join(EFFIGY_UNIT);
    if exists(&user_unit)? {
        return Err(migration(user_unit.display()));
    }
    #[cfg(target_os = "macos")]
    {
        let domain = checked_output(&Command::new(LAUNCHCTL, ["print", "system"]))?;
        if let Some(line) = domain.lines().find(|line| line.contains(EFFIGY_BROKER)) {
            return Err(migration(line.trim()));
        }
    }
    #[cfg(target_os = "linux")]
    for manager in ["--system", "--user"] {
        let command = Command::new(
            SYSTEMCTL,
            [
                manager,
                "show",
                "--property=LoadState",
                "--value",
                EFFIGY_UNIT,
            ],
        );
        let output = status(&command)?;
        let state = String::from_utf8_lossy(&output.stdout);
        match state.trim() {
            "not-found" => {}
            "" if !output.status.success() => return Err(command_error(&command, &output)),
            _ => return Err(migration(format!("{EFFIGY_UNIT} ({manager})"))),
        }
    }
    Ok(())
}

fn migration(found: impl std::fmt::Display) -> Error {
    Error::refused(format!(
        "found {found}; migrate or stop the existing gateway before installing Barge"
    ))
}

pub(super) fn ca_trusted(certificate: &Path) -> Result<bool> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Process::new("/usr/bin/security");
        // Evaluate a CA against the system anchors without network lookups.
        command.args(["verify-cert", "-p", "basic", "-l", "-L", "-c"]);
        command
    };
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Process::new("/usr/bin/openssl");
        command
            .arg("verify")
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR");
        command
    };
    let output = command.arg(certificate).output().map_err(|error| {
        Error::refused(format!(
            "cannot check system trust for {}: {error}",
            certificate.display()
        ))
    })?;
    Ok(output.status.success())
}

pub(super) fn verify_prerequisites(installed: &Installation) -> Result<()> {
    if !installed.executable.is_file() || !installed.mkcert.is_file() {
        return Err(Error::refused(
            "the installed barge and mkcert executables must be available",
        ));
    }
    #[cfg(target_os = "macos")]
    checked_output(&Command::new(
        LAUNCHCTL,
        ["print", &format!("gui/{}", installed.uid)],
    ))?;
    #[cfg(target_os = "linux")]
    {
        checked_output(&Command::new(
            SYSTEMCTL,
            ["is-active", "systemd-resolved.service"],
        ))?;
        checked_output(&Command::new(SYSTEMCTL, ["--user", "show-environment"]))?;
        if !installed.high_ports && !Path::new("/usr/sbin/setcap").is_file() {
            return Err(Error::refused(
                "setcap is required for ports 80 and 443; install libcap or use --high-ports",
            ));
        }
    }
    Ok(())
}

pub(super) fn check_ports(
    running: Option<&Status>,
    donor: Option<&Probe>,
    high_ports: bool,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    let command = Command::new("/usr/sbin/netstat", ["-anv", "-p", "tcp"]);
    #[cfg(target_os = "linux")]
    let command = Command::new("/usr/bin/ss", ["-H", "-lnutp"]);
    let tcp = checked_output(&command)?;
    #[cfg(target_os = "macos")]
    let udp = checked_output(&Command::new("/usr/sbin/netstat", ["-anv", "-p", "udp"]))?;
    #[cfg(target_os = "macos")]
    let inventory = format!("{tcp}\n{udp}");
    #[cfg(target_os = "linux")]
    let inventory = tcp;

    check_ports_inventory(&inventory, running, donor, high_ports)
}

/// Evaluate one listener inventory. A probed donor proves a gateway host
/// holds the control socket; its expected loopback listeners are excused so
/// a receipt refresh can bootstrap the reclaiming agent, while anything off
/// the standard gateway addresses still refuses.
fn check_ports_inventory(
    inventory: &str,
    running: Option<&Status>,
    donor: Option<&Probe>,
    high_ports: bool,
) -> Result<()> {
    let mut ports = vec![80, 443, DNS_PORT];
    if high_ports {
        ports.extend([FALLBACK_HTTP_PORT, FALLBACK_HTTPS_PORT]);
    }
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut excused = vec![
        ("udp", loopback, DNS_PORT),
        ("tcp", loopback, 80),
        ("tcp", loopback, 443),
    ];
    if high_ports {
        excused.push(("tcp", loopback, FALLBACK_HTTP_PORT));
        excused.push(("tcp", loopback, FALLBACK_HTTPS_PORT));
    }
    for bound in inventory.lines().filter_map(parse_listener) {
        if !ports.contains(&bound.port) {
            continue;
        }
        // A known gateway donor owns exactly the loopback listeners above;
        // anything else on a gateway port (wildcards, other addresses, DNS
        // over TCP) is a foreign squatter and still refuses.
        let gateway_owned = donor.is_some()
            && excused.iter().any(|(protocol, ip, port)| {
                bound.protocol.starts_with(protocol)
                    && bound.ip.parse::<IpAddr>().ok() == Some(*ip)
                    && bound.port == *port
            });
        let own = gateway_owned
            || running.is_some_and(|status| {
                let endpoints = &status.endpoints;
                let expected = if bound.protocol.starts_with("udp") {
                    [Some(endpoints.dns), None]
                } else {
                    [Some(endpoints.http), Some(endpoints.https)]
                };
                // Linux may hide PID attribution for a capability-bearing
                // process. Its authenticated control status still identifies
                // each exclusive, bound endpoint when the inventory omits PIDs.
                expected
                    .into_iter()
                    .flatten()
                    .any(|address| bound.matches(address, status.pid))
            });
        if !own {
            return Err(migration(format!(
                "a {} listener at {}:{}{}",
                bound.protocol,
                bound.ip,
                bound.port,
                if bound.pids.is_empty() {
                    String::new()
                } else {
                    format!(" (PID {:?})", bound.pids)
                }
            )));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Listener<'a> {
    protocol: &'a str,
    ip: &'a str,
    port: u16,
    pids: Vec<u32>,
}

impl Listener<'_> {
    fn matches(&self, address: std::net::SocketAddr, pid: u32) -> bool {
        self.port == address.port()
            && self.ip.parse::<std::net::IpAddr>() == Ok(address.ip())
            && self.pids.iter().all(|&owner| owner == pid)
    }
}

fn parse_listener(line: &str) -> Option<Listener<'_>> {
    let columns = line.split_whitespace().collect::<Vec<_>>();
    let protocol = *columns.first()?;
    if !(protocol.starts_with("tcp") || protocol.starts_with("udp")) {
        return None;
    }
    #[cfg(target_os = "macos")]
    let (local, delimiter, pids) = {
        let tcp = protocol.starts_with("tcp");
        if tcp && columns.get(5) != Some(&"LISTEN") {
            return None;
        }
        // Darwin 26 prints process:pid after the byte totals and watermarks.
        // Older views can omit the process label. Treat missing attribution
        // as unknown instead of mistaking a watermark for a process ID.
        let pid = columns
            .iter()
            .skip(if tcp { 6 } else { 5 })
            .find_map(|field| {
                let (_, pid) = field.rsplit_once(':')?;
                pid.parse::<u32>().ok().filter(|&pid| pid > 0)
            });
        (*columns.get(3)?, '.', pid.into_iter().collect())
    };
    #[cfg(target_os = "linux")]
    let (local, delimiter, pids) = (
        *columns.get(4)?,
        ':',
        line.split("pid=")
            .skip(1)
            .filter_map(|text| text.split(',').next()?.parse().ok())
            .collect(),
    );
    let (ip, port) = local.rsplit_once(delimiter)?;
    Some(Listener {
        protocol,
        ip: ip.trim_matches(['[', ']']),
        port: port.parse().ok()?,
        pids,
    })
}

pub(super) fn status(command: &Command) -> Result<Output> {
    Process::new(&command.program)
        .args(&command.args)
        .output()
        .map_err(|error| Error::refused(format!("cannot run {command}: {error}")))
}

fn checked_output(command: &Command) -> Result<String> {
    let output = status(command)?;
    if !output.status.success() {
        return Err(command_error(command, &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn command_error(command: &Command, output: &Output) -> Error {
    Error::refused(format!(
        "{command} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

pub(super) fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::refused(format!("path {} must be valid UTF-8", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_inventory_reads_process_pid_without_mistaking_watermarks() {
        let https =
            parse_listener("tcp4 0 0 127.0.0.1.443 *.* LISTEN 0 0 131072 131072 barge:1408 00100")
                .unwrap();
        assert_eq!(
            (https.ip, https.port, https.pids),
            ("127.0.0.1", 443, vec![1408])
        );
        let dns = parse_listener("udp4 0 0 127.0.0.1.15353 *.* 0 0 786896 9216 barge:1408 00180")
            .unwrap();
        assert_eq!(
            (dns.ip, dns.port, dns.pids),
            ("127.0.0.1", 15353, vec![1408])
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reinstall_reloads_a_loaded_job_to_clear_the_launch_constraint() {
        let installation = Installation {
            executable: PathBuf::from("/Applications/Barge/barge"),
            mkcert: PathBuf::from("/opt/homebrew/bin/mkcert"),
            service_dir: PathBuf::from("/Users/test/Library/LaunchAgents"),
            uid: 501,
            gid: 20,
            high_ports: false,
            suffixes: vec!["test".to_owned()],
            ca_root: None,
            ca_external: false,
        };
        let layout = Layout {
            root: PathBuf::from("/"),
            state: PathBuf::from("/Users/test/Library/Application Support/Barge/gateway"),
        };
        let service = service(&layout, &installation).unwrap();
        let mut steps = Vec::new();
        user_job(
            &installation,
            &service,
            true,
            Jobs {
                user: true,
                broker: false,
            },
            &mut steps,
        )
        .unwrap();
        // A reinstall over a loaded (possibly throttled) job must reload it
        // with the freshly installed executable instead of leaving the old
        // process or a pending throttle in place. Re-bootstrapping first drops
        // launchd's cached launch constraint for the previous binary, which a
        // plain binary replacement invalidates (OS_REASON_CODESIGNING).
        assert_eq!(steps.len(), 3);
        let args: Vec<Vec<String>> = steps
            .iter()
            .map(|step| match step {
                Step::UserCommand(command) => {
                    assert_eq!(command.program, PathBuf::from(LAUNCHCTL));
                    command.args.clone()
                }
                other => panic!("expected a launchctl step, got {other:?}"),
            })
            .collect();
        assert_eq!(
            args,
            vec![
                vec!["bootout".to_owned(), format!("gui/501/{USER_LABEL}"),],
                vec![
                    "bootstrap".to_owned(),
                    "gui/501".to_owned(),
                    service.path.display().to_string(),
                ],
                vec![
                    "kickstart".to_owned(),
                    "-k".to_owned(),
                    format!("gui/501/{USER_LABEL}"),
                ],
            ]
        );
    }

    fn probed_old_donor() -> Probe {
        Probe {
            identity: Some("effigy".to_owned()),
            version: 3,
        }
    }

    #[cfg(target_os = "macos")]
    fn donor_inventory() -> &'static str {
        "tcp4 0 0 127.0.0.1.80 *.* LISTEN 0 0 131072 131072 effigy:1408 00100\n\
         tcp4 0 0 127.0.0.1.443 *.* LISTEN 0 0 131072 131072 effigy:1408 00100\n\
         udp4 0 0 127.0.0.1.15353 *.* 0 0 786896 9216 effigy:1408 00180\n"
    }

    #[cfg(target_os = "linux")]
    fn donor_inventory() -> &'static str {
        "tcp LISTEN 0 128 127.0.0.1:80 0.0.0.0:* users:((\"effigy\",pid=1408,fd=3))\n\
         tcp LISTEN 0 128 127.0.0.1:443 0.0.0.0:* users:((\"effigy\",pid=1408,fd=4))\n\
         udp UNCONN 0 0 127.0.0.1:15353 0.0.0.0:* users:((\"effigy\",pid=1408,fd=5))\n"
    }

    #[test]
    fn probed_old_donor_excuses_exactly_its_standard_listeners() {
        // An old donor holding the standard ports lets a receipt refresh
        // proceed: the refreshed agent reclaims them through the handoff
        // (or waits the donor out).
        let donor = probed_old_donor();
        check_ports_inventory(donor_inventory(), None, Some(&donor), false).unwrap();
        // Without the probe the same listeners still refuse, so a fresh
        // install migrates explicitly.
        check_ports_inventory(donor_inventory(), None, None, false).unwrap_err();
        // Off-address listeners are not the donor's: a wildcard HTTPS
        // squatter still refuses even with the probe.
        #[cfg(target_os = "macos")]
        let squatter = "tcp4 0 0 *.443 *.* LISTEN 0 0 131072 131072 other:9 00100\n";
        #[cfg(target_os = "linux")]
        let squatter = "tcp LISTEN 0 128 0.0.0.0:443 0.0.0.0:* users:((\"other\",pid=9,fd=3))\n";
        let mut inventory = donor_inventory().to_owned();
        inventory.push_str(squatter);
        check_ports_inventory(&inventory, None, Some(&donor), false).unwrap_err();
        // DNS over TCP is not a gateway listener and still refuses.
        #[cfg(target_os = "macos")]
        let dns_tcp = "tcp4 0 0 127.0.0.1.15353 *.* LISTEN 0 0 131072 131072 other:9 00100\n";
        #[cfg(target_os = "linux")]
        let dns_tcp = "tcp LISTEN 0 128 127.0.0.1:15353 0.0.0.0:* users:((\"other\",pid=9,fd=3))\n";
        let mut inventory = donor_inventory().to_owned();
        inventory.push_str(dns_tcp);
        check_ports_inventory(&inventory, None, Some(&donor), false).unwrap_err();
        // Unrelated ports stay out of the check either way.
        #[cfg(target_os = "macos")]
        let other = "tcp4 0 0 127.0.0.1.8080 *.* LISTEN 0 0 131072 131072 other:9 00100\n";
        #[cfg(target_os = "linux")]
        let other = "tcp LISTEN 0 128 127.0.0.1:8080 0.0.0.0:* users:((\"other\",pid=9,fd=3))\n";
        let mut inventory = donor_inventory().to_owned();
        inventory.push_str(other);
        check_ports_inventory(&inventory, None, Some(&donor), false).unwrap();
    }

    #[test]
    fn port_inventory_keeps_conflicts_when_owner_is_unknown_or_different() {
        let own = "127.0.0.1:443".parse().unwrap();
        let mut listener = Listener {
            protocol: "tcp",
            ip: "127.0.0.1",
            port: 443,
            pids: vec![],
        };
        assert!(listener.matches(own, 100));
        listener.ip = "*";
        assert!(!listener.matches(own, 100));
        listener.ip = "127.0.0.1";
        listener.pids = vec![100, 101];
        assert!(!listener.matches(own, 100));
        listener.pids = vec![100];
        assert!(listener.matches(own, 100));
    }
}
