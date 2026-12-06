use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use barge::{Error, Result};
use barge_gateway::setup::{
    Command, ElevatedStep, ManagedFile, ResolverAction, ResolverPlan, DNS_PORT, MANAGED,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{installed_status, io_error, issuer, paths};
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

#[derive(Debug)]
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
        state: PathBuf,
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
                state,
            } => {
                write!(
                    out,
                    "run with CAROOT={:?} {} {}",
                    state.join("ca"),
                    program.display(),
                    if *install { "-install" } else { "-uninstall" }
                )
            }
        }
    }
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
    ) -> Result<Self> {
        let action = if install {
            ResolverAction::Install
        } else {
            ResolverAction::Remove
        };
        let resolver = ResolverPlan::new(
            &layout.root,
            platform::RESOLVER,
            &["test".to_owned()],
            DNS_PORT,
            action,
        )
        .map_err(refusal)?;
        let service = platform::service(layout, installed)?;
        let service_present = service.present().map_err(refusal)?;
        if jobs.user && !service_present {
            return Err(Error::refused(format!(
                "a gateway job is loaded without the expected file {}",
                service.path.display()
            )));
        }
        let payload = Payload::new(layout, installed)?;
        let ca = Step::Trust {
            install,
            program: installed.mkcert.clone(),
            state: layout.state.clone(),
        };
        let mut steps = Vec::new();
        if install {
            payload.install(installed, &mut steps);
            platform::broker(layout, installed, install, jobs, &mut steps)?;
            steps.extend(resolver.steps().iter().cloned().map(Step::Root));
            steps.push(ca);
            if !service_present {
                steps.push(Step::UserFile {
                    file: service.clone(),
                    create: true,
                });
            }
            platform::user_job(installed, &service, install, jobs, &mut steps)?;
        } else {
            platform::user_job(installed, &service, install, jobs, &mut steps)?;
            if service_present {
                steps.push(Step::UserFile {
                    file: service,
                    create: false,
                });
                platform::user_cleanup(&mut steps);
            }
            platform::broker(layout, installed, install, jobs, &mut steps)?;
            steps.extend(resolver.steps().iter().cloned().map(Step::Root));
            payload.remove(&mut steps);
            if layout
                .state
                .join("ca/rootCA.pem")
                .try_exists()
                .map_err(io_error)?
            {
                steps.push(ca);
            }
        }
        Ok(Self { steps, resolver })
    }

    fn apply(&self, mut execute: impl FnMut(&Step) -> Result<()>) -> Result<()> {
        for step in &self.steps {
            execute(step)?;
        }
        self.resolver.verify().map_err(refusal)
    }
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
    fn new(layout: &Layout, installed: &Installation) -> Result<Self> {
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
        let marker_present = marker.present().map_err(refusal)?;
        let executable_present = exists(&executable)?;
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

pub(super) async fn run(install: bool, dry_run: bool, high_ports: bool, json: bool) -> Result<()> {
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
    if install {
        platform::legacy_conflict(&layout, uid)?;
    }
    let current = match receipt {
        Some(ref receipt) if !install || receipt.high_ports == high_ports => receipt.clone(),
        Some(_) => {
            return Err(Error::refused(
                "uninstall the current Barge gateway before changing the port plan",
            ))
        }
        None => Installation::discover(uid, gid, high_ports)?,
    };
    if current.uid != uid {
        return Err(Error::refused(
            "this gateway installation belongs to another user",
        ));
    }
    let jobs = platform::jobs(&layout, &current)?;
    let plan = Plan::new(&layout, &current, install, jobs)?;
    if install {
        let running = installed_status(&paths.control, false).await?;
        if let Some(status) = &running {
            if receipt.is_none() || !jobs.user {
                return Err(Error::refused(format!(
                    "stop the foreground Barge gateway (PID {}) before installing its user service",
                    status.pid,
                )));
            }
        }
        platform::check_ports(running.as_ref(), high_ports)?;
        platform::verify_prerequisites(&current)?;
    }
    let steps = plan
        .steps
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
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
    plan.apply(elevate::execute)?;
    if install {
        let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(status) = installed_status(&paths.control, true).await? {
                    let (http, https) = if high_ports {
                        (barge_gateway::setup::FALLBACK_HTTP_PORT, barge_gateway::setup::FALLBACK_HTTPS_PORT)
                    } else { (80, 443) };
                    if status.endpoints.dns.port() == DNS_PORT
                        && status.endpoints.http.port() == http
                        && status.endpoints.https.port() == https
                    {
                        return Ok::<_, Error>(());
                    }
                    return Err(Error::refused("the running Barge gateway uses a different port plan"));
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }).await.map_err(|_| Error::refused("the installed gateway did not start; check the user service logs and retry install"))?;
        ready?;
    } else {
        fs::remove_file(layout.receipt()).map_err(io_error)?;
    }
    if json {
        show(install, dry_run, json, &steps)?;
    }
    Ok(())
}

impl Installation {
    fn discover(uid: u32, gid: u32, high_ports: bool) -> Result<Self> {
        let home = absolute_env("HOME")?;
        let service_dir = platform::service_dir(&home)?;
        Ok(Self {
            executable: env::current_exe().map_err(io_error)?,
            mkcert: find_mkcert()?,
            service_dir,
            uid,
            gid,
            high_ports,
        })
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
        println!("No Barge gateway installation found");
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
    serde_json::from_reader(file.take(65536))
        .map(Some)
        .map_err(|error| Error::refused(format!("cannot read {}: {error}", path.display())))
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

    #[test]
    fn install_and_uninstall_plan_routes_machine_writes_through_elevation() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout {
            root: tmp.path().join("system"),
            state: tmp.path().join("state/gateway"),
        };
        let installation = Installation {
            executable: tmp.path().join("bin/barge"),
            mkcert: tmp.path().join("bin/mkcert"),
            service_dir: tmp.path().join("user-services"),
            uid: 1000,
            gid: 1000,
            high_ports: false,
        };
        let service = platform::service(&layout, &installation).unwrap();
        let install = Plan::new(&layout, &installation, true, platform::Jobs::default()).unwrap();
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
        #[cfg(target_os = "macos")]
        let socket = {
            let path = layout.system(barge_gateway::bind_broker::SOCKET_PATH);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            // The fake executor only needs a pathname. The Mac VM exercises
            // removal against launchd's actual socket.
            fs::write(&path, []).unwrap();
            path
        };
        let uninstall =
            Plan::new(&layout, &installation, false, platform::Jobs::default()).unwrap();
        uninstall.apply(&mut fake).unwrap();
        #[cfg(target_os = "macos")]
        assert!(!socket.exists());
        assert!(!service.present().unwrap());
        assert!(writes.iter().all(|path| !path.exists()));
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

        let error = platform::legacy_conflict(&layout, 1000).unwrap_err();
        assert!(error
            .to_string()
            .contains("dev.effigy.gateway.bind-broker.501.plist"));
        assert_eq!(
            fs::read_to_string(&definition).unwrap(),
            "foreign definition"
        );
        assert!(!layout.state.exists());
    }
}
