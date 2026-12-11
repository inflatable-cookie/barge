use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use barge::{Error, Result};
use barge_gateway::setup::{
    normalize_suffixes, Command, ElevatedStep, ManagedFile, ResolverAction, ResolverPlan,
    DEFAULT_SUFFIX, DNS_PORT, MANAGED,
};
use barge_gateway::{Client, Config, Mkcert};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{current_host_status, gateway_error, io_error, paths};
use crate::args::{expect_no_positionals, Options};
use crate::output::document;

mod elevate;
mod platform;

const RECEIPT: &str = "installation.json";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Installation {
    executable: PathBuf,
    mkcert: PathBuf,
    service_dir: PathBuf,
    uid: u32,
    gid: u32,
    high_ports: bool,
    #[serde(default = "default_suffixes")]
    suffixes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ca_root: Option<PathBuf>,
    #[serde(default)]
    ca_external: bool,
}

fn default_suffixes() -> Vec<String> {
    vec![DEFAULT_SUFFIX.to_owned()]
}

#[derive(Debug)]
struct Layout {
    root: PathBuf,
    state: PathBuf,
}

impl Layout {
    fn system(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn receipt(&self) -> PathBuf {
        self.state.join(RECEIPT)
    }
}

#[derive(Clone, Debug)]
enum Step {
    Root(ElevatedStep),
    #[cfg(target_os = "macos")]
    RemoveBrokerSocket(PathBuf),
    UserCommand(Command),
    UserFile {
        file: ManagedFile,
        create: bool,
    },
    Payload {
        source: PathBuf,
        target: PathBuf,
        capability_group: Option<u32>,
    },
    RemovePayload {
        target: PathBuf,
        marker: ManagedFile,
    },
    Trust {
        install: bool,
        program: PathBuf,
        ca_root: PathBuf,
        external: bool,
    },
}

impl std::fmt::Display for Step {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root(step) => write!(out, "{step}"),
            #[cfg(target_os = "macos")]
            Self::RemoveBrokerSocket(path) => write!(out, "remove elevated {}", path.display()),
            Self::UserCommand(command) => write!(out, "run {command}"),
            Self::UserFile { file, create: true } => {
                write!(out, "create {}\n{}", file.path.display(), file.contents)
            }
            Self::UserFile {
                file,
                create: false,
            } => write!(out, "remove {}", file.path.display()),
            Self::Payload {
                source,
                target,
                capability_group,
            } => {
                write!(
                    out,
                    "install root-owned executable {} from {}",
                    target.display(),
                    source.display()
                )?;
                if let Some(group) = capability_group {
                    write!(
                        out,
                        "\nrestrict execution to root and group {group} (0750)\nrun elevated /usr/sbin/setcap cap_net_bind_service=ep {}",
                        target.display()
                    )?;
                }
                Ok(())
            }
            Self::RemovePayload { target, .. } => {
                write!(out, "remove elevated {}", target.display())
            }
            Self::Trust {
                install,
                program,
                ca_root,
                ..
            } => {
                write!(
                    out,
                    "run with CAROOT={:?} {} {}",
                    ca_root,
                    program.display(),
                    if *install { "-install" } else { "-uninstall" }
                )
            }
        }
    }
}

/// Whether the installed user job file matches, is absent, or is a Barge
/// file with stale contents (such as the legacy `gateway serve` verb) that a
/// reinstall upgrades in place. Foreign files without the Barge ownership
/// marker still refuse instead of upgrading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceState {
    Current,
    Missing,
    Upgrade,
}

fn service_state(service: &ManagedFile, inspect: bool) -> Result<ServiceState> {
    if !inspect {
        return Ok(ServiceState::Missing);
    }
    match service.present() {
        Ok(true) => Ok(ServiceState::Current),
        Ok(false) => Ok(ServiceState::Missing),
        Err(_) if is_managed_upgrade(service) => Ok(ServiceState::Upgrade),
        Err(error) => Err(refusal(error)),
    }
}

fn is_managed_upgrade(service: &ManagedFile) -> bool {
    fs::read_to_string(&service.path).is_ok_and(|contents| contents.contains(MANAGED))
}

/// Whether this user has a Barge gateway installation receipt, used by
/// `gateway status` to say when Barge is installed but not hosting.
pub(super) fn barge_installed() -> bool {
    let paths = match super::paths() {
        Ok(paths) => paths,
        Err(_) => return false,
    };
    let layout = Layout {
        root: PathBuf::from("/"),
        state: paths.state,
    };
    matches!(read_receipt(&layout), Ok(Some(_)))
}

#[derive(Debug)]
struct Plan {
    steps: Vec<Step>,
    resolver: ResolverPlan,
}

impl Plan {
    fn new(
        layout: &Layout,
        installed: &Installation,
        install: bool,
        jobs: platform::Jobs,
        trust: Option<Step>,
    ) -> Result<Self> {
        Self::build(layout, installed, install, jobs, trust, true)
    }

    fn build(
        layout: &Layout,
        installed: &Installation,
        install: bool,
        jobs: platform::Jobs,
        trust: Option<Step>,
        inspect: bool,
    ) -> Result<Self> {
        let action = if install {
            ResolverAction::Install
        } else {
            ResolverAction::Remove
        };
        let resolver = if inspect {
            ResolverPlan::new(
                &layout.root,
                platform::RESOLVER,
                &installed.suffixes,
                DNS_PORT,
                action,
            )
        } else {
            ResolverPlan::preview_install(
                &layout.root,
                platform::RESOLVER,
                &installed.suffixes,
                DNS_PORT,
            )
        }
        .map_err(refusal)?;
        let service = platform::service(layout, installed)?;
        let service_state = service_state(&service, inspect)?;
        let service_present = matches!(service_state, ServiceState::Current);
        let service_needs_write =
            matches!(service_state, ServiceState::Missing | ServiceState::Upgrade);
        if jobs.user && !service_present && !matches!(service_state, ServiceState::Upgrade) {
            return Err(Error::refused(format!(
                "a gateway job is loaded without the expected file {}",
                service.path.display()
            )));
        }
        let payload = Payload::new(layout, installed, inspect)?;
        let mut steps = Vec::new();
        if install {
            payload.install(installed, &mut steps);
            platform::broker(layout, installed, install, jobs, inspect, &mut steps)?;
            steps.extend(resolver.steps().iter().cloned().map(Step::Root));
            steps.extend(trust);
            if service_needs_write {
                steps.push(Step::UserFile {
                    file: service.clone(),
                    create: true,
                });
            }
            platform::user_job(installed, &service, install, jobs, &mut steps)?;
        } else {
            platform::user_job(installed, &service, install, jobs, &mut steps)?;
            if service_present || matches!(service_state, ServiceState::Upgrade) {
                steps.push(Step::UserFile {
                    file: service,
                    create: false,
                });
                platform::user_cleanup(&mut steps);
            }
            platform::broker(layout, installed, install, jobs, inspect, &mut steps)?;
            steps.extend(resolver.steps().iter().cloned().map(Step::Root));
            payload.remove(&mut steps);
            steps.extend(trust);
        }
        Ok(Self { steps, resolver })
    }

    fn step_text(&self) -> Vec<String> {
        self.steps.iter().map(ToString::to_string).collect()
    }

    fn apply(&self, mut execute: impl FnMut(&Step) -> Result<()>) -> Result<()> {
        for step in &self.steps {
            execute(step)?;
        }
        self.resolver.verify().map_err(refusal)
    }

    fn uninstall(
        &self,
        layout: &Layout,
        installed: &Installation,
        mut execute: impl FnMut(&Step) -> Result<()>,
    ) -> Result<()> {
        self.apply(|step| {
            execute(step).map_err(|error| {
                if cfg!(target_os = "macos") && matches!(step, Step::Trust { install: false, .. }) {
                    macos_untrust_error(layout, installed, error)
                } else {
                    error
                }
            })
        })?;
        fs::remove_file(layout.receipt()).map_err(io_error)
    }
}

fn macos_untrust_error(layout: &Layout, installed: &Installation, error: Error) -> Error {
    let Some(state_dir) = layout.state.parent() else {
        return error;
    };
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    Error::new(
        error.kind(),
        format!(
            "Could not remove trust for the Barge gateway CA at {}. It may still be trusted.\n\
             {}\n\
             To finish, run this command from a macOS desktop session as the account that installed the gateway.\n\
             BARGE_STATE_DIR={} {} gateway uninstall",
            layout.state.join("ca/rootCA.pem").display(),
            error.message(),
            quote(state_dir),
            quote(&installed.executable),
        ),
    )
}

#[derive(Debug)]
struct Payload {
    marker: Option<ManagedFile>,
    executable: Option<PathBuf>,
    marker_present: bool,
    executable_present: bool,
    directory_removable: bool,
}

impl Payload {
    fn new(layout: &Layout, installed: &Installation, inspect: bool) -> Result<Self> {
        if installed.high_ports {
            return Ok(Self {
                marker: None,
                executable: None,
                marker_present: false,
                executable_present: false,
                directory_removable: false,
            });
        }
        let directory = layout.system(platform::PAYLOAD_DIR);
        let marker = ManagedFile {
            path: directory.join("owner"),
            contents: format!("{MANAGED}\nuid={}\n", installed.uid),
        };
        let executable = directory.join("barge");
        let marker_present = inspect && marker.present().map_err(refusal)?;
        let executable_present = inspect && exists(&executable)?;
        if executable_present && !marker_present {
            return Err(Error::refused(format!(
                "{} is already occupied",
                executable.display()
            )));
        }
        let directory_removable = if marker_present {
            fs::read_dir(&directory)
                .map_err(io_error)?
                .try_fold(true, |only_owned, entry| {
                    let name = entry?.file_name();
                    Ok::<_, io::Error>(only_owned && (name == "owner" || name == "barge"))
                })
                .map_err(io_error)?
        } else {
            false
        };
        Ok(Self {
            marker: Some(marker),
            executable: Some(executable),
            marker_present,
            executable_present,
            directory_removable,
        })
    }

    fn install(&self, installed: &Installation, steps: &mut Vec<Step>) {
        if let (Some(marker), Some(target)) = (&self.marker, &self.executable) {
            if !self.marker_present {
                steps.push(Step::Root(ElevatedStep::Create(marker.clone())));
            }
            steps.push(Step::Payload {
                source: installed.executable.clone(),
                target: target.clone(),
                capability_group: cfg!(target_os = "linux").then_some(installed.gid),
            });
        }
    }

    fn remove(&self, steps: &mut Vec<Step>) {
        if let (Some(marker), Some(path)) = (&self.marker, &self.executable) {
            if self.executable_present {
                steps.push(Step::RemovePayload {
                    target: path.clone(),
                    marker: marker.clone(),
                });
            }
            if self.marker_present {
                steps.push(Step::Root(ElevatedStep::Remove(marker.clone())));
            }
            if self.directory_removable {
                if let Some(directory) = marker.path.parent() {
                    steps.push(Step::Root(ElevatedStep::Run(Command::new(
                        "/bin/rmdir",
                        [directory.display().to_string()],
                    ))));
                }
            }
        }
    }
}

pub(super) async fn run(install: bool, args: &[String], json: bool) -> Result<()> {
    let (values, flags, repeat): (&[_], &[_], _) = if install {
        (&["ca-root"], &["dry-run", "high-ports"], Some("suffix"))
    } else {
        (&[], &["dry-run"], None)
    };
    let options = Options::parse_repeated(args, values, flags, repeat)?;
    expect_no_positionals(&options)?;
    let dry_run = options.flag("dry-run");
    let high_ports = options.flag("high-ports");
    if high_ports && !cfg!(target_os = "linux") {
        return Err(Error::usage("--high-ports is only available on Linux"));
    }
    let paths = paths()?;
    let layout = Layout {
        root: PathBuf::from("/"),
        state: paths.state,
    };
    let (uid, gid) = identity();
    if uid == 0 {
        return Err(Error::refused(
            "run gateway setup as the account that will host it; Barge elevates system changes",
        ));
    }

    let receipt = read_receipt(&layout)?;
    if !install && receipt.is_none() {
        return show(false, dry_run, json, &[]);
    }
    let legacy = if install {
        platform::legacy_conflict(&layout)
    } else {
        Ok(())
    };
    let legacy = if dry_run {
        legacy
    } else {
        legacy?;
        Ok(())
    };
    let ca_root = options
        .values
        .get("ca-root")
        .map(|path| {
            fs::canonicalize(path).map_err(|error| {
                Error::refused(format!("cannot open CA directory {path:?}: {error}"))
            })
        })
        .transpose()?;
    let suffixes = normalize_suffixes(&options.repeated).map_err(gateway_error)?;
    let current = if let Some(current) = &receipt {
        current.check_options(install, high_ports, &suffixes, ca_root.as_deref())?;
        current.clone()
    } else {
        Installation::discover(uid, gid, high_ports, suffixes, ca_root)?
    };
    if current.uid != uid {
        return Err(Error::refused(
            "this gateway installation belongs to another user",
        ));
    }
    let trust = current.trust_step(&layout.state, install, platform::ca_trusted)?;
    let checked = async {
        legacy?;
        let jobs = platform::jobs(&layout, &current)?;
        if install {
            install_preflight(&paths.control, &current, receipt.is_some(), jobs.user).await?;
        }
        Plan::new(&layout, &current, install, jobs, trust.clone())
    }
    .await;
    let plan = match checked {
        Ok(plan) => plan,
        Err(blocked) if install && dry_run => {
            return show_blocked_install(&layout, &current, trust, blocked, |steps| {
                show(true, true, json, steps)
            });
        }
        Err(error) => return Err(error),
    };
    let steps = plan.step_text();
    if dry_run || !json {
        show(install, dry_run, json, &steps)?;
    }
    if dry_run {
        return Ok(());
    }

    // Setup calls for this account serialize before any system change. Refuse
    // a stale plan if another call installed or removed the receipt meanwhile.
    let _lock = lock_setup(&layout.state)?;
    if read_receipt(&layout)? != receipt {
        return Err(Error::refused(
            "gateway installation changed while planning; run the command again",
        ));
    }
    if install && receipt.is_none() {
        write_receipt(&layout, &current)?;
    }
    if install {
        plan.apply(elevate::execute)?;
        wait_until_ready(&paths.control, high_ports, uid).await?;
    } else {
        plan.uninstall(&layout, &current, elevate::execute)?;
    }
    if json {
        show(install, dry_run, json, &steps)?;
    } else if install {
        println!("installed the gateway");
    } else {
        println!("uninstalled the gateway");
    }
    Ok(())
}

// launchd throttles a repeatedly failing LaunchAgent for about 10 s before it
// restarts. Poll for the gateway a bounded 10-15 s instead of declaring a
// reinstall failed while the agent is still coming up.
#[cfg(target_os = "macos")]
const READY_TIMEOUT_SECS: u64 = 15;
#[cfg(not(target_os = "macos"))]
const READY_TIMEOUT_SECS: u64 = 10;

#[cfg(target_os = "macos")]
fn not_started(uid: u32) -> Error {
    Error::refused(format!(
        "the installed gateway did not start; check `launchctl print gui/{uid}/{}` \
         and the user service logs, then retry install",
        platform::USER_LABEL,
    ))
}

#[cfg(not(target_os = "macos"))]
fn not_started(_uid: u32) -> Error {
    Error::refused(
        "the installed gateway did not start; check the user service logs and retry install",
    )
}

/// Bound ports observed on one readiness probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ready {
    http: u16,
    https: u16,
    dns: u16,
}

async fn wait_until_ready(control: &Path, high_ports: bool, uid: u32) -> Result<()> {
    use barge_gateway::setup::{FALLBACK_HTTPS_PORT, FALLBACK_HTTP_PORT};
    use std::time::Duration;

    let ports = if high_ports {
        (FALLBACK_HTTP_PORT, FALLBACK_HTTPS_PORT)
    } else {
        (80, 443)
    };
    poll_ready(
        Duration::from_secs(READY_TIMEOUT_SECS),
        Duration::from_millis(100),
        uid,
        || async {
            Ok(current_host_status(control)
                .await
                .filter(|status| status.identity == super::IDENTITY)
                .map(|status| {
                    let endpoints = status.endpoints;
                    Ready {
                        http: endpoints.http.port(),
                        https: endpoints.https.port(),
                        dns: endpoints.dns.port(),
                    }
                }))
        },
        ports,
    )
    .await
}

async fn poll_ready<F, Fut>(
    timeout: std::time::Duration,
    interval: std::time::Duration,
    uid: u32,
    mut probe: F,
    ports: (u16, u16),
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<Ready>>>,
{
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(ready) = probe().await? {
                if (ready.http, ready.https) == ports && ready.dns == DNS_PORT {
                    return Ok(());
                }
                return Err(Error::refused(
                    "the running Barge gateway uses a different port plan",
                ));
            }
            tokio::time::sleep(interval).await;
        }
    })
    .await
    .map_err(|_| not_started(uid))?
}

/// Whether install proceeds given the answering host. A Barge receipt means
/// Barge owns hosting precedence, so refresh proceeds even when the agent is
/// unloaded and a foreign host holds the gateway: bootstrapping the new
/// `--replace` agent reclaims it through the handoff. Without a receipt, a
/// foreign host refuses so the operator migrates explicitly.
fn install_gate(
    running: Option<&barge_gateway::Status>,
    receipt_present: bool,
    agent_loaded: bool,
) -> Result<Option<&barge_gateway::Status>> {
    match running {
        Some(status) if status.identity == super::IDENTITY => {
            if receipt_present && agent_loaded {
                Ok(running)
            } else {
                Err(Error::refused(format!(
                    "stop the foreground Barge gateway (PID {}) before installing its user service",
                    status.pid,
                )))
            }
        }
        Some(_) if receipt_present => Ok(running),
        Some(status) => Err(Error::refused(format!(
            "gateway {} (PID {}) is already running; migrate or stop it before installing Barge",
            status.identity, status.pid
        ))),
        None => Ok(None),
    }
}

async fn install_preflight(
    control: &Path,
    current: &Installation,
    receipt_present: bool,
    agent_loaded: bool,
) -> Result<()> {
    let running = current_host_status(control).await;
    // A pre-protocol-4 donor answers no status, but the probe still proves a
    // gateway holds the socket, so the port check can excuse exactly its
    // expected loopback listeners for the coming reclaim.
    let probed = if running.is_none() {
        Client::probe(control).await.ok()
    } else {
        None
    };
    let running = install_gate(running.as_ref(), receipt_present, agent_loaded)?;
    // A foreign host tolerated above keeps its listeners: a versioned host
    // matches its own endpoints, and a probed old donor matches the standard
    // gateway addresses, so the port check excuses them for the coming
    // handoff. Without a receipt there is no excuse and the donor's
    // listeners refuse, so the operator migrates explicitly.
    let donor = probed.as_ref().filter(|_| receipt_present);
    platform::check_ports(running, donor, current.high_ports)?;
    platform::verify_prerequisites(current)
}

fn show_blocked_install(
    layout: &Layout,
    current: &Installation,
    trust: Option<Step>,
    blocked: Error,
    show_steps: impl FnOnce(&[String]) -> Result<()>,
) -> Result<()> {
    let preview = Plan::build(
        layout,
        current,
        true,
        platform::Jobs::default(),
        trust,
        false,
    )?;
    show_steps(&preview.step_text())?;
    Err(blocked)
}

impl Installation {
    fn discover(
        uid: u32,
        gid: u32,
        high_ports: bool,
        suffixes: Vec<String>,
        ca_root: Option<PathBuf>,
    ) -> Result<Self> {
        let home = absolute_env("HOME")?;
        let service_dir = platform::service_dir(&home)?;
        Ok(Self {
            executable: env::current_exe().map_err(io_error)?,
            mkcert: find_mkcert()?,
            service_dir,
            uid,
            gid,
            high_ports,
            suffixes: if suffixes.is_empty() {
                default_suffixes()
            } else {
                suffixes
            },
            ca_external: ca_root.is_some(),
            ca_root,
        })
    }

    fn check_options(
        &self,
        install: bool,
        high_ports: bool,
        suffixes: &[String],
        ca: Option<&Path>,
    ) -> Result<()> {
        if install
            && (self.high_ports != high_ports
                || (!suffixes.is_empty() && self.suffixes != suffixes)
                || ca.is_some_and(|ca| self.ca_root.as_deref() != Some(ca)))
        {
            return Err(Error::refused(
                "uninstall the current Barge gateway before changing its ports, suffixes or CA",
            ));
        }
        Ok(())
    }

    fn trust_step(
        &self,
        state: &Path,
        install: bool,
        trusted: impl FnOnce(&Path) -> Result<bool>,
    ) -> Result<Option<Step>> {
        let ca_root = self.ca_root.clone().unwrap_or_else(|| state.join("ca"));
        let certificate = ca_root.join("rootCA.pem");
        if install {
            if self.ca_external {
                ca_issuer(&ca_root, &self.mkcert, true)?;
            }
            if certificate.try_exists().map_err(io_error)? && trusted(&certificate)? {
                return Ok(None);
            }
        } else if self.ca_external || !certificate.try_exists().map_err(io_error)? {
            return Ok(None);
        }
        Ok(Some(Step::Trust {
            install,
            ca_root,
            program: self.mkcert.clone(),
            external: self.ca_external,
        }))
    }
}

pub(super) fn configure(config: Config) -> Result<Config> {
    let layout = Layout {
        root: PathBuf::from("/"),
        state: config.paths.state.clone(),
    };
    let program = env::var_os("BARGE_GATEWAY_MKCERT").map(PathBuf::from);
    let Some(installation) = read_receipt(&layout)? else {
        let program = program.unwrap_or_else(|| PathBuf::from("mkcert"));
        return Ok(config.with_issuer(Mkcert::new(program).with_ca_root(layout.state.join("ca"))));
    };
    let mut config = config.with_issuer(ca_issuer(
        &installation
            .ca_root
            .unwrap_or_else(|| layout.state.join("ca")),
        &program.unwrap_or(installation.mkcert),
        installation.ca_external,
    )?);
    config.local_tlds = installation.suffixes;
    Ok(config)
}

fn ca_issuer(root: &Path, program: &Path, external: bool) -> Result<Mkcert> {
    let issuer = Mkcert::new(program);
    if external {
        issuer
            .with_existing_ca_root(root)
            .map_err(|error| Error::refused(error.to_string()))
    } else {
        Ok(issuer.with_ca_root(root))
    }
}

fn absolute_env(name: &str) -> Result<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Error::refused(format!("{name} needs to be an absolute directory")))
}

fn find_mkcert() -> Result<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("mkcert"))
        .find(|path| {
            path.metadata()
                .is_ok_and(|file| file.is_file() && file.mode() & 0o111 != 0)
        })
        .ok_or_else(|| Error::refused("mkcert was not found on PATH"))
}

fn identity() -> (u32, u32) {
    // SAFETY: these calls take no arguments and only read this process's IDs.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

fn show(install: bool, dry_run: bool, json: bool, steps: &[String]) -> Result<()> {
    if json {
        let operation = if install { "install" } else { "uninstall" };
        return document(
            "barge.gateway.setup/1",
            vec![
                ("operation", json!(operation)),
                ("dry_run", json!(dry_run)),
                ("steps", json!(steps)),
            ],
        );
    }
    if steps.is_empty() {
        println!("found no gateway installation");
    } else {
        for step in steps {
            println!("{step}");
        }
    }
    Ok(())
}

fn lock_setup(state: &Path) -> Result<File> {
    match DirBuilder::new().recursive(true).mode(0o700).create(state) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io_error(error)),
    }
    let meta = state.symlink_metadata().map_err(io_error)?;
    if !meta.is_dir() || meta.uid() != identity().0 || meta.mode() & 0o077 != 0 {
        return Err(Error::refused(format!(
            "{} must be an owner-only directory",
            state.display()
        )));
    }
    let file = File::options()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(state.join("install.lock"))
        .map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(Error::refused(
            "gateway installation lock must be a regular file",
        ));
    }
    file.try_lock().map_err(|error| {
        Error::refused(format!("cannot take gateway installation lock: {error}"))
    })?;
    Ok(file)
}

fn read_receipt(layout: &Layout) -> Result<Option<Installation>> {
    use std::io::Read;
    let path = layout.receipt();
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    let meta = file.metadata().map_err(io_error)?;
    if !meta.is_file()
        || meta.uid() != identity().0
        || meta.mode() & 0o077 != 0
        || meta.len() > 65536
    {
        return Err(Error::refused(format!(
            "invalid gateway installation record {}",
            path.display()
        )));
    }
    let installation: Installation = serde_json::from_reader(file.take(65536))
        .map_err(|error| Error::refused(format!("cannot read {}: {error}", path.display())))?;
    if installation.ca_external != installation.ca_root.is_some()
        || installation
            .ca_root
            .as_ref()
            .is_some_and(|root| !root.is_absolute())
        || installation.suffixes.is_empty()
    {
        return Err(Error::refused(format!(
            "invalid gateway installation record {}",
            path.display()
        )));
    }
    Ok(Some(installation))
}

fn write_receipt(layout: &Layout, installation: &Installation) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(&layout.state).map_err(io_error)?;
    serde_json::to_writer(&mut staged, installation)
        .map_err(|error| Error::new(barge::ErrorKind::Io, error.to_string()))?;
    staged.flush().map_err(io_error)?;
    staged.as_file().sync_all().map_err(io_error)?;
    staged
        .persist_noclobber(layout.receipt())
        .map_err(|error| io_error(error.error))?;
    File::open(&layout.state)
        .and_then(|dir| dir.sync_all())
        .map_err(io_error)
}

fn exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(error)),
    }
}

fn refusal(error: barge_gateway::Error) -> Error {
    Error::refused(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn installation_at(root: &Path) -> Installation {
        Installation {
            executable: root.join("owner's bin/barge"),
            mkcert: root.join("bin/mkcert"),
            service_dir: root.join("user-services"),
            uid: 1000,
            gid: 1000,
            high_ports: false,
            suffixes: vec!["dev.example.co.uk".to_owned(), DEFAULT_SUFFIX.to_owned()],
            ca_root: None,
            ca_external: false,
        }
    }

    fn fixture_trust(installation: &Installation, layout: &Layout, install: bool) -> Option<Step> {
        installation
            .trust_step(&layout.state, install, |_| {
                panic!("managed CA should not probe")
            })
            .unwrap()
    }

    #[test]
    fn install_and_uninstall_plan_routes_machine_writes_through_elevation() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout {
            root: tmp.path().join("system"),
            state: tmp.path().join("owner's state/gateway"),
        };
        let installation = installation_at(tmp.path());
        let service = platform::service(&layout, &installation).unwrap();
        let install = Plan::new(
            &layout,
            &installation,
            true,
            platform::Jobs::default(),
            fixture_trust(&installation, &layout, true),
        )
        .unwrap();
        let steps = install.step_text().join("\n");
        assert!(steps.contains("dev.example.co.uk"));
        assert!(steps.contains("test"));
        assert!(!layout.root.exists());
        assert!(!service.path.exists());
        let mut writes = Vec::new();
        let mut fake = |step: &Step| {
            match step {
                Step::Root(ElevatedStep::Create(file)) | Step::UserFile { file, create: true } => {
                    if matches!(step, Step::Root(_)) {
                        assert!(file.path.starts_with(&layout.root));
                        writes.push(file.path.clone());
                    }
                    fs::create_dir_all(file.path.parent().unwrap()).map_err(io_error)?;
                    fs::write(&file.path, &file.contents).map_err(io_error)?;
                }
                Step::Root(ElevatedStep::Remove(file))
                | Step::UserFile {
                    file,
                    create: false,
                } => {
                    fs::remove_file(&file.path).map_err(io_error)?;
                }
                Step::Payload { target, .. } => {
                    fs::write(target, "fixture image").map_err(io_error)?
                }
                Step::RemovePayload { target, .. } => fs::remove_file(target).map_err(io_error)?,
                #[cfg(target_os = "macos")]
                Step::RemoveBrokerSocket(path) => fs::remove_file(path).map_err(io_error)?,
                _ => {}
            }
            Ok(())
        };
        install.apply(&mut fake).unwrap();
        assert!(service.present().unwrap());
        assert!(install
            .resolver
            .files()
            .iter()
            .all(|file| file.present().unwrap()));
        let cert = layout.state.join("ca/rootCA.pem");
        fs::create_dir_all(cert.parent().unwrap()).unwrap();
        fs::write(&cert, "fixture CA").unwrap();
        write_receipt(&layout, &installation).unwrap();
        #[cfg(target_os = "macos")]
        let socket = {
            let path = layout.system(barge_gateway::bind_broker::SOCKET_PATH);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            // The fake executor only needs a pathname. The Mac VM exercises
            // removal against launchd's actual socket.
            fs::write(&path, []).unwrap();
            path
        };
        let uninstall = Plan::new(
            &layout,
            &installation,
            false,
            platform::Jobs::default(),
            fixture_trust(&installation, &layout, false),
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        let uninstall = {
            let denied = "The authorization was denied since no user interaction was possible.";
            let error = uninstall
                .uninstall(&layout, &installation, |step| {
                    if matches!(step, Step::Trust { install: false, .. }) {
                        return Err(io_error(io::Error::other(denied)));
                    }
                    fake(step)
                })
                .unwrap_err();
            assert_eq!(error.kind(), barge::ErrorKind::Io);
            assert!(error.message().contains(denied));
            assert!(error.message().contains(cert.to_str().unwrap()));
            assert!(error.message().contains("macOS desktop session"));
            let base = tmp.path().to_string_lossy().replace('\'', "'\\''");
            assert!(error.message().ends_with(&format!(
                "BARGE_STATE_DIR='{base}/owner'\\''s state' '{base}/owner'\\''s bin/barge' gateway uninstall"
            )));
            assert_eq!(read_receipt(&layout).unwrap(), Some(installation.clone()));
            assert!(!socket.exists());
            assert!(!service.present().unwrap());
            assert!(uninstall
                .resolver
                .files()
                .iter()
                .all(|file| !file.path.exists()));
            assert!(!layout
                .system(barge_gateway::bind_broker::PLIST_PATH)
                .exists());
            assert!(!layout.system(platform::PAYLOAD_DIR).join("barge").exists());
            Plan::new(
                &layout,
                &installation,
                false,
                platform::Jobs::default(),
                fixture_trust(&installation, &layout, false),
            )
            .unwrap()
        };
        let mut trust_removed = false;
        uninstall
            .uninstall(&layout, &installation, |step| {
                trust_removed |= matches!(step, Step::Trust { install: false, .. });
                fake(step)
            })
            .unwrap();
        assert!(trust_removed);
        assert_eq!(read_receipt(&layout).unwrap(), None);
        #[cfg(target_os = "macos")]
        assert!(!socket.exists());
        assert!(!service.present().unwrap());
        assert!(writes.iter().all(|path| !path.exists()));
    }

    #[test]
    fn reinstall_upgrades_a_legacy_serve_plist_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout {
            root: tmp.path().join("system"),
            state: tmp.path().join("state/gateway"),
        };
        let installation = installation_at(tmp.path());
        let service = platform::service(&layout, &installation).unwrap();
        assert!(
            service.contents.contains("--replace"),
            "the installed agent must reclaim hosting: {}",
            service.contents
        );
        // The previously installed agent used the legacy verb.
        #[cfg(target_os = "macos")]
        let legacy = service.contents.replace(
            "<string>start</string><string>--replace</string>",
            "<string>serve</string>",
        );
        #[cfg(not(target_os = "macos"))]
        let legacy = service
            .contents
            .replace("gateway start --replace", "gateway start");
        assert_ne!(legacy, service.contents);
        assert!(
            legacy.contains(MANAGED),
            "the legacy file is still a Barge file"
        );
        fs::create_dir_all(service.path.parent().unwrap()).unwrap();
        fs::write(&service.path, &legacy).unwrap();
        // The stale managed file is an upgrade, not a foreign conflict.
        assert_eq!(
            service_state(&service, true).unwrap(),
            ServiceState::Upgrade
        );
        // A reinstall over the loaded legacy job upgrades the file instead of
        // refusing, and still restarts the agent.
        #[cfg(target_os = "macos")]
        let jobs = platform::Jobs {
            user: true,
            ..Default::default()
        };
        #[cfg(not(target_os = "macos"))]
        let jobs = platform::Jobs { user: true };
        let plan = Plan::new(
            &layout,
            &installation,
            true,
            jobs,
            fixture_trust(&installation, &layout, true),
        )
        .unwrap();
        assert!(
            plan.steps.iter().any(|step| matches!(
                step,
                Step::UserFile { file, create: true } if file.contents == service.contents
            )),
            "the plan rewrites the stale agent file"
        );
        // The executor overwrites stale managed files in place.
        super::elevate::execute(&Step::UserFile {
            file: service.clone(),
            create: true,
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&service.path).unwrap(), service.contents);
        assert_eq!(
            service_state(&service, true).unwrap(),
            ServiceState::Current
        );
    }

    async fn hosted_status(
        root: &std::path::Path,
        identity: &str,
    ) -> (
        tempfile::TempDir,
        barge_gateway::Paths,
        barge_gateway::Status,
        tokio::task::JoinHandle<()>,
    ) {
        use barge_gateway::{Client, Config, Election};
        // Oxide's scratch path can exceed the Unix socket address limit.
        let dir = tempfile::Builder::new()
            .prefix("gw-gate-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = barge_gateway::Paths::new(dir.path().join(root));
        let mut config = Config::private(paths.state.clone());
        config.identity = identity.to_owned();
        config.control_shutdown = true;
        let Election::Host(host) = barge_gateway::elect(config).await.unwrap() else {
            panic!("fixture host failed to elect");
        };
        let task = tokio::spawn(host.serve(std::future::pending()));
        while !paths.control.exists() {
            tokio::task::yield_now().await;
        }
        let mut client = Client::connect(&paths.control).await.unwrap();
        let status = client.status().await.unwrap();
        assert_eq!(status.identity, identity);
        (dir, paths, status, task)
    }

    #[tokio::test]
    async fn install_gate_refreshes_a_receipt_past_a_foreign_host() {
        let (_barge_dir, _, barge_status, barge_task) =
            hosted_status(std::path::Path::new("barge"), super::super::IDENTITY).await;
        let (_foreign_dir, _, foreign_status, foreign_task) =
            hosted_status(std::path::Path::new("foreign"), "effigy").await;
        // Barge running: an installed, loaded agent reinstalls in place, while
        // a foreground host without the agent refuses.
        assert!(install_gate(Some(&barge_status), true, true).is_ok());
        let foreground = install_gate(Some(&barge_status), false, false).unwrap_err();
        assert!(foreground.to_string().contains("foreground"));
        assert!(install_gate(Some(&barge_status), true, false).is_err());
        // Foreign host with a receipt: refresh proceeds so bootstrapping the
        // new `--replace` agent reclaims hosting through the handoff. This is
        // the unloaded-agent and codesigning-removal recovery path.
        assert!(install_gate(Some(&foreign_status), true, false).is_ok());
        assert!(install_gate(Some(&foreign_status), true, true).is_ok());
        // Foreign host without a receipt: refuse for explicit migration.
        let foreign = install_gate(Some(&foreign_status), false, false).unwrap_err();
        assert!(foreign.to_string().contains("migrate"));
        // No host: proceed either way.
        assert!(install_gate(None, true, false).is_ok());
        assert!(install_gate(None, false, false).is_ok());
        barge_task.abort();
        foreign_task.abort();
    }

    #[tokio::test]
    async fn current_host_status_reports_any_identity_and_nothing_when_absent() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (_dir, paths, status, task) =
            hosted_status(std::path::Path::new("any"), "effigy").await;
        let seen = super::super::current_host_status(&paths.control)
            .await
            .unwrap();
        assert_eq!(seen.identity, status.identity);
        assert_eq!(seen.pid, status.pid);
        task.abort();
        let _ = task.await;
        // A missing socket answers nothing.
        assert!(
            super::super::current_host_status(&paths.control.with_extension("missing"))
                .await
                .is_none()
        );
        // An old-protocol donor cannot serve status, so readiness and the
        // preflight gate see no host while the probe still names it.
        let old_root = _dir.path().join("old");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&old_root)
            .unwrap();
        let sock = old_root.join("control.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        let old = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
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
                    let reply = serde_json::json!({"version": 3, "identity": "effigy"});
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
        assert!(super::super::current_host_status(&sock).await.is_none());
        let probe = barge_gateway::Client::probe(&sock).await;
        assert!(probe.is_ok(), "probe failed: {probe:?}");
        let probe = probe.unwrap();
        assert_eq!(probe.identity.as_deref(), Some("effigy"));
        old.abort();
    }

    #[test]
    fn existing_effigy_definition_refuses_before_a_plan_can_write() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout {
            root: tmp.path().join("system"),
            state: tmp.path().join("state/gateway"),
        };
        let definition =
            layout.system("/Library/LaunchDaemons/dev.effigy.gateway.bind-broker.501.plist");
        fs::create_dir_all(definition.parent().unwrap()).unwrap();
        fs::write(&definition, "foreign definition").unwrap();

        let resolver = ResolverPlan::preview_install(
            &layout.root,
            platform::RESOLVER,
            &default_suffixes(),
            DNS_PORT,
        )
        .unwrap();
        let foreign_resolver = &resolver.files()[0].path;
        fs::create_dir_all(foreign_resolver.parent().unwrap()).unwrap();
        fs::write(foreign_resolver, "foreign resolver").unwrap();

        let blocked = platform::legacy_conflict(&layout).unwrap_err();
        let installation = installation_at(tmp.path());
        let trust = fixture_trust(&installation, &layout, true);
        let error = show_blocked_install(&layout, &installation, trust, blocked, |steps| {
            assert!(steps.iter().any(|line| line.contains("dev.example.co.uk")));
            assert!(steps
                .iter()
                .any(|line| line.contains("root-owned executable")));
            assert!(steps.iter().any(|line| line.contains("mkcert -install")));
            assert!(steps.iter().any(|line| line.contains("user-services")));
            Ok(())
        })
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("dev.effigy.gateway.bind-broker.501.plist"));
        assert_eq!(
            fs::read_to_string(&definition).unwrap(),
            "foreign definition"
        );
        assert_eq!(
            fs::read_to_string(foreign_resolver).unwrap(),
            "foreign resolver"
        );
        assert!(!layout.state.exists());
    }

    #[test]
    fn adopts_trusted_external_ca_and_keeps_it_on_uninstall() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout {
            root: tmp.path().join("system"),
            state: tmp.path().join("state/gateway"),
        };
        let ca = tmp.path().join("mkcert");
        fs::create_dir(&ca).unwrap();
        fs::set_permissions(&ca, fs::Permissions::from_mode(0o755)).unwrap();
        let cert = ca.join("rootCA.pem");
        let key = ca.join("rootCA-key.pem");
        fs::write(&cert, "fixture CA").unwrap();
        fs::write(&key, "fixture private key").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();

        let mut installation = installation_at(tmp.path());
        installation.ca_external = true;
        installation.ca_root = Some(ca);
        let refused = installation
            .trust_step(&layout.state, true, |_| {
                panic!("insecure key must fail first")
            })
            .unwrap_err();
        assert!(refused.message().contains("private key"));
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();

        let mut checked = false;
        let trust = installation
            .trust_step(&layout.state, true, |path| {
                assert_eq!(path, cert);
                checked = true;
                Ok(true)
            })
            .unwrap();
        assert!(checked);
        assert!(trust.is_none());
        let install = Plan::new(
            &layout,
            &installation,
            true,
            platform::Jobs::default(),
            trust,
        )
        .unwrap();
        assert!(install
            .steps
            .iter()
            .all(|step| !matches!(step, Step::Trust { .. })));
        assert!(matches!(
            installation
                .trust_step(&layout.state, true, |_| Ok(false))
                .unwrap(),
            Some(Step::Trust {
                external: true,
                install: true,
                ..
            })
        ));

        fs::create_dir_all(&layout.state).unwrap();
        write_receipt(&layout, &installation).unwrap();
        let persisted = read_receipt(&layout).unwrap().unwrap();
        assert_eq!(persisted, installation);
        let host_config = configure(Config::private(&layout.state)).unwrap();
        assert_eq!(host_config.local_tlds, installation.suffixes);
        let trust = persisted
            .trust_step(&layout.state, false, |_| {
                panic!("external CA must be left alone")
            })
            .unwrap();
        let uninstall =
            Plan::new(&layout, &persisted, false, platform::Jobs::default(), trust).unwrap();
        uninstall
            .uninstall(&layout, &persisted, |step| {
                assert!(!matches!(step, Step::Trust { .. }));
                Ok(())
            })
            .unwrap();
        assert!(!layout.receipt().exists());
        assert_eq!(fs::read_to_string(cert).unwrap(), "fixture CA");
        assert_eq!(fs::read_to_string(key).unwrap(), "fixture private key");
    }

    #[test]
    fn legacy_receipt_uses_managed_ca_and_default_suffix() {
        let legacy: Installation = serde_json::from_value(json!({
            "executable": "/bin/barge", "mkcert": "/bin/mkcert", "service_dir": "/services",
            "uid": 1000, "gid": 1000, "high_ports": false
        }))
        .unwrap();
        assert_eq!(legacy.suffixes, default_suffixes());
        assert!(!legacy.ca_external);
        assert!(legacy.ca_root.is_none());
    }

    fn ready() -> Ready {
        Ready {
            http: 80,
            https: 443,
            dns: DNS_PORT,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_arriving_after_a_throttle_pause_counts_as_installed() {
        use std::time::Duration;

        // launchd may hold a restarted agent back for about 10 seconds, so
        // readiness arrives 12 seconds into simulated time: after the old
        // 10-second deadline with margin, inside the macOS budget.
        async fn attempt(timeout_secs: u64) -> std::result::Result<(u32, Duration), Error> {
            let start = tokio::time::Instant::now();
            let answered_at = Duration::from_secs(12);
            let mut polls = 0;
            poll_ready(
                Duration::from_secs(timeout_secs),
                Duration::from_millis(100),
                501,
                || {
                    polls += 1;
                    let answered = start.elapsed() >= answered_at;
                    async move { Ok(if answered { Some(ready()) } else { None }) }
                },
                (80, 443),
            )
            .await?;
            Ok((polls, start.elapsed()))
        }

        // The former 10-second deadline still times out on this curve.
        assert!(attempt(10).await.is_err());
        // The macOS budget waits the throttle out instead of failing early.
        let (polls, elapsed) = attempt(15).await.unwrap();
        assert!(elapsed >= Duration::from_secs(12));
        assert!(
            polls > 110,
            "expected sustained polling, got {polls} probes"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_timeout_names_the_launchd_check() {
        use std::time::Duration;

        // The throttle wait stays bounded at about 10-15 seconds, and the
        // macOS budget clears the ~10 s launchd throttle window.
        #[cfg(target_os = "macos")]
        assert!(
            (11..=15).contains(&READY_TIMEOUT_SECS),
            "macOS budget must clear the throttle inside a 15 s bound, got {}",
            READY_TIMEOUT_SECS
        );
        #[cfg(not(target_os = "macos"))]
        assert!((10..=15).contains(&READY_TIMEOUT_SECS));
        let error = poll_ready(
            Duration::from_secs(READY_TIMEOUT_SECS),
            Duration::from_millis(100),
            501,
            || async { Ok(None) },
            (80, 443),
        )
        .await
        .unwrap_err();
        #[cfg(target_os = "macos")]
        assert!(
            error
                .message()
                .contains("launchctl print gui/501/dev.barge.gateway"),
            "unexpected diagnostic: {}",
            error.message()
        );
        #[cfg(not(target_os = "macos"))]
        assert!(
            error.message().contains("user service logs"),
            "unexpected diagnostic: {}",
            error.message()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_rejects_a_different_port_plan() {
        use std::time::Duration;

        let error = poll_ready(
            Duration::from_secs(READY_TIMEOUT_SECS),
            Duration::from_millis(100),
            501,
            || async {
                Ok(Some(Ready {
                    https: 18443,
                    ..ready()
                }))
            },
            (80, 443),
        )
        .await
        .unwrap_err();
        assert!(error.message().contains("different port plan"));
    }
}
