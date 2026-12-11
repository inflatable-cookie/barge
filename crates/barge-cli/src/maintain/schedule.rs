use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use barge::{Barge, Error, Result};
#[cfg(any(target_os = "macos", test))]
use barge_gateway::setup::plist_path;
use barge_gateway::setup::Command;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::args::{expect_no_positionals, Options};
use crate::output::document;

const MANAGED_MARKER: &str = "Managed by Barge maintain";
const RECEIPT_DIR: &str = "maintain";
const RECEIPT_FILE: &str = "installation.json";
#[cfg(any(target_os = "macos", test))]
const INTERVAL_SECS: u64 = 3600;

#[cfg(target_os = "macos")]
const LAUNCHD_LABEL: &str = "dev.barge.maintain";
#[cfg(target_os = "macos")]
const LAUNCHCTL: &str = "/bin/launchctl";

#[cfg(any(target_os = "linux", test))]
const SERVICE_UNIT: &str = "barge-maintain.service";
#[cfg(any(target_os = "linux", test))]
const TIMER_UNIT: &str = "barge-maintain.timer";
#[cfg(target_os = "linux")]
const SYSTEMCTL: &str = "/usr/bin/systemctl";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Installation {
    executable: PathBuf,
    state_dir: PathBuf,
    service_dir: PathBuf,
    uid: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ManagedFile {
    path: PathBuf,
    contents: String,
}

impl ManagedFile {
    /// Inspect an existing destination. Symlinks, non-regular files, and files
    /// lacking Barge's managed marker are refused so operator edits or foreign
    /// definitions are never overwritten or deleted.
    fn inspect(&self) -> Result<FileState> {
        let Some(contents) = self.read_managed_contents()? else {
            return Ok(FileState::Absent);
        };
        if contents == self.contents {
            Ok(FileState::Exact)
        } else {
            Ok(FileState::ManagedOther)
        }
    }

    fn has_explicit_budget(&self) -> Result<bool> {
        let Some(contents) = self.read_managed_contents()? else {
            return Ok(false);
        };
        Ok(explicit_budget_argument(&contents))
    }

    fn read_managed_contents(&self) -> Result<Option<String>> {
        match self.path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(self.conflict()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(error)),
        }
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .map_err(io_error)?;
        if !file.metadata().map_err(io_error)?.is_file() {
            return Err(self.conflict());
        }
        let mut contents = String::new();
        file.take(65536)
            .read_to_string(&mut contents)
            .map_err(|_| self.conflict())?;
        if !contents.contains(MANAGED_MARKER) {
            return Err(self.conflict());
        }
        Ok(Some(contents))
    }

    fn conflict(&self) -> Error {
        Error::refused(format!(
            "{} exists with contents or a file type Barge did not install",
            self.path.display()
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileState {
    Absent,
    Exact,
    ManagedOther,
}

#[derive(Clone, Debug)]
enum Step {
    UserFile { file: ManagedFile, create: bool },
    UserCommand(Command),
    Notice(String),
}

impl std::fmt::Display for Step {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UserFile { file, create: true } => {
                write!(out, "create {}\n{}", file.path.display(), file.contents)
            }
            Self::UserFile {
                file,
                create: false,
            } => write!(out, "remove {}", file.path.display()),
            Self::UserCommand(command) => write!(out, "run {command}"),
            Self::Notice(message) => write!(out, "note: {message}"),
        }
    }
}

pub(super) fn run(install: bool, args: &[String], json: bool) -> Result<()> {
    let options = Options::parse(args, &[], &["dry-run"])?;
    expect_no_positionals(&options)?;
    let dry_run = options.flag("dry-run");
    let uid = effective_uid();
    if uid == 0 {
        return Err(Error::refused(
            "run maintain install as the user account that owns the storage; Barge installs a per-user timer",
        ));
    }
    let state_dir = Barge::open_read_only()?.state_dir().to_path_buf();
    let maintain_state_dir = state_dir.join(RECEIPT_DIR);
    let receipt = read_receipt(&maintain_state_dir)?;

    if !install && receipt.is_none() {
        let current = Installation::discover(uid, state_dir)?;
        let files = unit_files(&current)?;
        let any_managed = files
            .iter()
            .map(ManagedFile::inspect)
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .any(|state| state != FileState::Absent);
        if !any_managed {
            return show(false, dry_run, json, &[]);
        }
        return run_with_installation(false, dry_run, json, &maintain_state_dir, None, current);
    }

    let current = if install {
        Installation::discover(uid, state_dir)?
    } else if let Some(stored) = &receipt {
        stored.clone()
    } else {
        Installation::discover(uid, state_dir)?
    };

    if current.uid != uid {
        return Err(Error::refused(
            "this maintenance schedule belongs to another user",
        ));
    }

    run_with_installation(
        install,
        dry_run,
        json,
        &maintain_state_dir,
        receipt.as_ref(),
        current,
    )
}

fn run_with_installation(
    install: bool,
    dry_run: bool,
    json: bool,
    maintain_state_dir: &Path,
    receipt: Option<&Installation>,
    current: Installation,
) -> Result<()> {
    let plan = build_plan(&current, install, !dry_run)?;
    let steps = plan.iter().map(ToString::to_string).collect::<Vec<_>>();
    if dry_run || !json {
        show(install, dry_run, json, &steps)?;
    }
    if dry_run {
        return Ok(());
    }

    let _lock = lock_setup(maintain_state_dir)?;
    if read_receipt(maintain_state_dir)?.as_ref() != receipt {
        return Err(Error::refused(
            "maintenance schedule changed while planning; run the command again",
        ));
    }
    for step in &plan {
        execute(step)?;
    }
    if install {
        write_receipt(maintain_state_dir, &current)?;
    } else {
        remove_receipt(maintain_state_dir)?;
    }
    if json {
        show(install, dry_run, json, &steps)?;
    } else if install {
        println!("installed the maintenance schedule");
    } else {
        println!("uninstalled the maintenance schedule");
    }
    Ok(())
}

impl Installation {
    fn discover(uid: u32, state_dir: PathBuf) -> Result<Self> {
        let home = absolute_env("HOME")?;
        let service_dir = service_dir(&home)?;
        let executable = env::current_exe().map_err(io_error)?;
        if !executable.is_file() {
            return Err(Error::refused(format!(
                "barge executable {} is not a regular file",
                executable.display()
            )));
        }
        Ok(Self {
            executable,
            state_dir,
            service_dir,
            uid,
        })
    }
}

fn service_dir(home: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    return Ok(home.join("Library/LaunchAgents"));
    #[cfg(target_os = "linux")]
    {
        let config = env::var_os("XDG_CONFIG_HOME")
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

fn unit_files(installed: &Installation) -> Result<Vec<ManagedFile>> {
    #[cfg(target_os = "macos")]
    {
        Ok(vec![macos_plist(installed)?])
    }
    #[cfg(target_os = "linux")]
    {
        linux_units(installed)
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_plist(installed: &Installation) -> Result<ManagedFile> {
    let executable = plist_path(&installed.executable).map_err(io_error)?;
    let state_dir = plist_path(&installed.state_dir).map_err(io_error)?;
    Ok(ManagedFile {
        path: installed.service_dir.join("dev.barge.maintain.plist"),
        contents: format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
            <!-- {MANAGED_MARKER} -->\n\
            <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
            <plist version=\"1.0\">\n\
            <dict>\n\
            \t<key>Label</key>\n\
            \t<string>dev.barge.maintain</string>\n\
            \t<key>ProgramArguments</key>\n\
            \t<array>\n\
            \t\t<string>{executable}</string>\n\
            \t\t<string>maintain</string>\n\
            \t</array>\n\
            \t<key>EnvironmentVariables</key>\n\
            \t<dict>\n\
            \t\t<key>BARGE_STATE_DIR</key>\n\
            \t\t<string>{state_dir}</string>\n\
            \t</dict>\n\
            \t<key>StartInterval</key>\n\
            \t<integer>{INTERVAL_SECS}</integer>\n\
            \t<key>ProcessType</key>\n\
            \t<string>Background</string>\n\
            \t<!-- No throttled-I/O key: launchd applies IOPOL_THROTTLE for it,\n\
            \t     which starved maintain on a busy disk. The process sets\n\
            \t     IOPOL_UTILITY itself instead. -->\n\
            </dict>\n\
            </plist>\n"
        ),
    })
}

#[cfg(any(target_os = "linux", test))]
fn linux_units(installed: &Installation) -> Result<Vec<ManagedFile>> {
    let executable = systemd_value(&installed.executable)?;
    let state_dir = systemd_value(&installed.state_dir)?;
    let service = ManagedFile {
        path: installed.service_dir.join(SERVICE_UNIT),
        contents: format!(
            "# {MANAGED_MARKER}\n\
            [Unit]\n\
            Description=Barge storage housekeeping\n\n\
            [Service]\n\
            Type=oneshot\n\
            Environment=\"BARGE_STATE_DIR={state_dir}\"\n\
            ExecStart=\"{executable}\" maintain\n\
            # Best-effort I/O at the lowest level: the idle class starved maintain.\n\
            IOSchedulingClass=best-effort\n\
            IOSchedulingPriority=7\n"
        ),
    };
    let timer = ManagedFile {
        path: installed.service_dir.join(TIMER_UNIT),
        contents: format!(
            "# {MANAGED_MARKER}\n\
            [Unit]\n\
            Description=Hourly Barge storage housekeeping\n\n\
            [Timer]\n\
            OnBootSec=5m\n\
            OnUnitActiveSec=1h\n\
            Persistent=true\n\n\
            [Install]\n\
            WantedBy=timers.target\n"
        ),
    };
    Ok(vec![service, timer])
}

#[cfg(any(target_os = "linux", test))]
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

fn build_plan(
    installed: &Installation,
    install: bool,
    inspect_live_jobs: bool,
) -> Result<Vec<Step>> {
    let files = unit_files(installed)?;
    let states = files
        .iter()
        .map(ManagedFile::inspect)
        .collect::<Result<Vec<_>>>()?;

    let mut steps = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let plist = &files[0];
        let state = states[0];
        let domain = format!("gui/{}", installed.uid);
        let job = format!("{domain}/{LAUNCHD_LABEL}");
        let loaded = if inspect_live_jobs {
            launchctl_loaded(&job)?
        } else {
            false
        };
        if install {
            let needs_reload = state == FileState::ManagedOther;
            if needs_reload && plist.has_explicit_budget()? {
                steps.push(Step::Notice(
                    "the scheduled job has an explicit --budget; replacing it with plain `barge maintain` so maintain-config.json controls the budget".to_string(),
                ));
            }
            if loaded && needs_reload {
                steps.push(Step::UserCommand(Command::new(
                    LAUNCHCTL,
                    ["bootout", &job],
                )));
            }
            if state != FileState::Exact {
                steps.push(Step::UserFile {
                    file: plist.clone(),
                    create: true,
                });
            }
            if !loaded || needs_reload {
                steps.push(Step::UserCommand(Command::new(
                    LAUNCHCTL,
                    ["bootstrap", &domain, path_text(&plist.path)?],
                )));
            }
        } else {
            if loaded {
                steps.push(Step::UserCommand(Command::new(
                    LAUNCHCTL,
                    ["bootout", &job],
                )));
            }
            if state != FileState::Absent {
                steps.push(Step::UserFile {
                    file: plist.clone(),
                    create: false,
                });
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let active = if inspect_live_jobs {
            systemctl_active(TIMER_UNIT)?
        } else {
            false
        };
        if install {
            let mut changed = false;
            for (file, state) in files.iter().zip(&states) {
                if *state != FileState::Exact {
                    changed = true;
                    if *state == FileState::ManagedOther && file.has_explicit_budget()? {
                        steps.push(Step::Notice(
                            "the scheduled job has an explicit --budget; replacing it with plain `barge maintain` so maintain-config.json controls the budget".to_string(),
                        ));
                    }
                    steps.push(Step::UserFile {
                        file: file.clone(),
                        create: true,
                    });
                }
            }
            if changed {
                steps.push(Step::UserCommand(Command::new(
                    SYSTEMCTL,
                    ["--user", "daemon-reload"],
                )));
            }
            if changed || !active {
                steps.push(Step::UserCommand(Command::new(
                    SYSTEMCTL,
                    ["--user", "enable", "--now", TIMER_UNIT],
                )));
            }
        } else {
            let any_present = states.iter().any(|state| *state != FileState::Absent);
            if active || any_present {
                steps.push(Step::UserCommand(Command::new(
                    SYSTEMCTL,
                    ["--user", "disable", "--now", TIMER_UNIT],
                )));
            }
            for (file, state) in files.iter().zip(&states) {
                if *state != FileState::Absent {
                    steps.push(Step::UserFile {
                        file: file.clone(),
                        create: false,
                    });
                }
            }
            if any_present {
                steps.push(Step::UserCommand(Command::new(
                    SYSTEMCTL,
                    ["--user", "daemon-reload"],
                )));
            }
        }
    }

    Ok(steps)
}

fn execute(step: &Step) -> Result<()> {
    match step {
        Step::UserFile { file, create } => user_file(file, *create),
        Step::UserCommand(command) => run_command(command),
        Step::Notice(_) => Ok(()),
    }
}

fn explicit_budget_argument(contents: &str) -> bool {
    if let Some(array) = contents
        .split_once("<array>")
        .and_then(|(_, rest)| rest.split_once("</array>"))
        .map(|(array, _)| array)
    {
        let args = array
            .split("<string>")
            .skip(1)
            .filter_map(|part| part.split_once("</string>").map(|(arg, _)| arg));
        if has_budget_after_maintain(args) {
            return true;
        }
    }

    contents
        .lines()
        .filter_map(|line| line.trim().strip_prefix("ExecStart="))
        .any(|command| has_budget_after_maintain(command.split_whitespace()))
}

fn has_budget_after_maintain<'a>(args: impl IntoIterator<Item = &'a str>) -> bool {
    let mut found_maintain = false;
    for arg in args {
        if found_maintain && (arg == "--budget" || arg.starts_with("--budget=")) {
            return true;
        }
        if arg == "maintain" {
            found_maintain = true;
        }
    }
    false
}

fn user_file(file: &ManagedFile, create: bool) -> Result<()> {
    let state = file.inspect()?;
    if create {
        if state == FileState::Exact {
            return Ok(());
        }
        let parent = file.path.parent().ok_or_else(|| {
            Error::refused(format!("{} has no parent directory", file.path.display()))
        })?;
        fs::create_dir_all(parent).map_err(io_error)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
        staged
            .write_all(file.contents.as_bytes())
            .map_err(io_error)?;
        staged.as_file().sync_all().map_err(io_error)?;
        if state == FileState::ManagedOther {
            staged
                .persist(&file.path)
                .map_err(|error| io_error(error.error))?;
        } else {
            staged
                .persist_noclobber(&file.path)
                .map_err(|error| io_error(error.error))?;
        }
    } else if state != FileState::Absent {
        fs::remove_file(&file.path).map_err(io_error)?;
    }
    Ok(())
}

fn run_command(command: &Command) -> Result<()> {
    let output = run_status(command)?;
    if !output.status.success() {
        return Err(Error::refused(format!(
            "{command} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn run_status(command: &Command) -> Result<Output> {
    Process::new(&command.program)
        .args(&command.args)
        .output()
        .map_err(|error| Error::refused(format!("cannot run {command}: {error}")))
}

#[cfg(target_os = "macos")]
fn launchctl_loaded(job: &str) -> Result<bool> {
    Ok(run_status(&Command::new(LAUNCHCTL, ["print", job]))?
        .status
        .success())
}

#[cfg(target_os = "linux")]
fn systemctl_active(unit: &str) -> Result<bool> {
    Ok(
        run_status(&Command::new(SYSTEMCTL, ["--user", "is-active", unit]))?
            .status
            .success(),
    )
}

fn show(install: bool, dry_run: bool, json: bool, steps: &[String]) -> Result<()> {
    if json {
        let operation = if install { "install" } else { "uninstall" };
        return document(
            "barge.maintain.setup/1",
            vec![
                ("operation", json!(operation)),
                ("dry_run", json!(dry_run)),
                ("steps", json!(steps)),
            ],
        );
    }
    if steps.is_empty() {
        println!(
            "{}",
            if install {
                "maintenance schedule is already up to date"
            } else {
                "found no maintenance schedule"
            }
        );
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
    if !meta.is_dir() || meta.uid() != effective_uid() || meta.mode() & 0o077 != 0 {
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
            "maintenance installation lock must be a regular file",
        ));
    }
    file.try_lock().map_err(|error| {
        Error::refused(format!(
            "cannot take maintenance installation lock: {error}"
        ))
    })?;
    Ok(file)
}

fn read_receipt(state: &Path) -> Result<Option<Installation>> {
    let path = state.join(RECEIPT_FILE);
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
        || meta.uid() != effective_uid()
        || meta.mode() & 0o077 != 0
        || meta.len() > 65536
    {
        return Err(Error::refused(format!(
            "invalid maintenance installation record {}",
            path.display()
        )));
    }
    let installation: Installation = serde_json::from_reader(file.take(65536))
        .map_err(|error| Error::refused(format!("cannot read {}: {error}", path.display())))?;
    Ok(Some(installation))
}

fn write_receipt(state: &Path, installation: &Installation) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(state).map_err(io_error)?;
    serde_json::to_writer(&mut staged, installation)
        .map_err(|error| Error::new(barge::ErrorKind::Io, error.to_string()))?;
    staged.flush().map_err(io_error)?;
    staged.as_file().sync_all().map_err(io_error)?;
    staged
        .persist(state.join(RECEIPT_FILE))
        .map_err(|error| io_error(error.error))?;
    File::open(state)
        .and_then(|dir| dir.sync_all())
        .map_err(io_error)
}

fn remove_receipt(state: &Path) -> Result<()> {
    let path = state.join(RECEIPT_FILE);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn absolute_env(name: &str) -> Result<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Error::refused(format!("{name} needs to be an absolute directory")))
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "macos")]
fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::refused(format!("path {} must be valid UTF-8", path.display())))
}

fn io_error(error: io::Error) -> Error {
    Error::new(barge::ErrorKind::Io, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_macos_plist_and_linux_units_with_managed_markers() {
        let installation = Installation {
            executable: PathBuf::from("/usr/local/bin/barge"),
            state_dir: PathBuf::from("/Users/kit/Library/Application Support/barge"),
            service_dir: PathBuf::from("/Users/kit/Library/LaunchAgents"),
            uid: 501,
        };
        let plist = macos_plist(&installation).unwrap();
        assert!(plist.path.ends_with("dev.barge.maintain.plist"));
        assert!(plist.contents.contains(MANAGED_MARKER));
        assert!(plist
            .contents
            .contains("<key>StartInterval</key>\n\t<integer>3600</integer>"));
        assert!(plist
            .contents
            .contains("<string>/usr/local/bin/barge</string>"));
        assert!(plist.contents.contains("<string>maintain</string>"));
        assert!(!plist.contents.contains("<key>LowPriorityIO</key>"));
        assert!(!plist.contents.contains("LowPriorityIO"));
        assert!(plist
            .contents
            .contains("<key>ProcessType</key>\n\t<string>Background</string>"));

        #[cfg(target_os = "macos")]
        {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("dev.barge.maintain.plist");
            fs::write(&path, &plist.contents).unwrap();
            let status = Process::new("/usr/bin/plutil")
                .args(["-lint", "-s"])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "generated plist failed plutil -lint");
        }

        let units = linux_units(&installation).unwrap();
        assert_eq!(units.len(), 2);
        assert!(units[0].path.ends_with("barge-maintain.service"));
        assert!(units[0].contents.contains(MANAGED_MARKER));
        assert!(units[0].contents.contains("IOSchedulingClass=best-effort"));
        assert!(units[0].contents.contains("IOSchedulingPriority=7"));
        assert!(units[0]
            .contents
            .contains("ExecStart=\"/usr/local/bin/barge\" maintain"));
        assert!(units[1].path.ends_with("barge-maintain.timer"));
        assert!(units[1].contents.contains(MANAGED_MARKER));
        assert!(units[1].contents.contains("OnUnitActiveSec=1h"));
    }

    #[test]
    fn refuses_foreign_schedule_file_on_install_and_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let installation = Installation {
            executable: PathBuf::from("/usr/local/bin/barge"),
            state_dir: tmp.path().join("state"),
            service_dir: tmp.path().join("services"),
            uid: 501,
        };
        let files = unit_files(&installation).unwrap();
        fs::create_dir_all(&installation.service_dir).unwrap();
        fs::write(&files[0].path, "custom operator file\n").unwrap();
        for install in [true, false] {
            let error = build_plan(&installation, install, false).unwrap_err();
            assert_eq!(error.kind(), barge::ErrorKind::Refused);
        }
    }

    #[test]
    fn install_rewrites_managed_jobs_with_an_explicit_budget() {
        let temp = tempfile::tempdir().unwrap();
        let installation = Installation {
            executable: PathBuf::from("/usr/local/bin/barge"),
            state_dir: temp.path().join("state"),
            service_dir: temp.path().join("services"),
            uid: 501,
        };
        fs::create_dir_all(&installation.service_dir).unwrap();
        let files = unit_files(&installation).unwrap();
        let legacy = if files[0].contents.contains("<array>") {
            files[0]
                .contents
                .replace(
                    "<string>maintain</string>",
                    "<string>maintain</string>\n\t\t<string>--budget</string>\n\t\t<string>30m</string>",
                )
        } else {
            files[0]
                .contents
                .replace("maintain\n", "maintain --budget 30m\n")
        };
        fs::write(&files[0].path, legacy).unwrap();

        let plan = build_plan(&installation, true, false).unwrap();
        assert!(plan.iter().any(|step| matches!(step, Step::Notice(_))));
        let replacement = plan.iter().find_map(|step| match step {
            Step::UserFile { file, create: true } if file.path == files[0].path => {
                Some(&file.contents)
            }
            _ => None,
        });
        let Some(replacement) = replacement else {
            panic!("the managed schedule should be rewritten");
        };
        assert!(replacement.contains("maintain"));
        assert!(!replacement.contains("--budget"));
    }

    #[test]
    fn detects_separate_and_equals_budget_arguments_after_maintain() {
        assert!(explicit_budget_argument(
            "<array><string>/bin/barge</string><string>maintain</string><string>--budget</string><string>30m</string></array>"
        ));
        assert!(explicit_budget_argument(
            "ExecStart=\"/bin/barge\" maintain --budget=30m"
        ));
        assert!(!explicit_budget_argument(
            "ExecStart=\"/bin/barge\" maintain"
        ));
        assert!(!explicit_budget_argument(
            "ExecStart=\"/bin/barge\" --budget 30m maintain"
        ));
    }
}
