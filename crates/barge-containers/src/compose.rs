//! Bounded Compose execution on Docker and nerdctl, including Colima.
//!
//! Supply the Compose model as files and serialize operations on a project
//! with other writers. Compose controls what its model expands into paths,
//! commands and engine arguments. In particular, nerdctl 2.3.1 expands
//! service environment entries into nested run arguments. Use mounted
//! Compose secrets for nerdctl startup secrets and the private exec
//! environment for values needed by an exec process.

mod environment;
mod inventory;
mod progress;
mod teardown;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::cli_support::{has_nul, validate_argv, validate_label, validate_name};
use crate::parse::COMPOSE_PROJECT_LABEL;
use crate::process::check_cancelled;
use crate::transport::TransportSpec;
use crate::{Docker, Environment, Error, FailureOutput, Invocation, Nerdctl};

pub use crate::process::OutputStream;
pub use inventory::{ComposeContainer, ComposePort, PsScope};
pub use progress::{parse_progress, ProgressEvent, ProgressKind};
pub use teardown::{ManagedStop, StopOutcome};

const UP: &str = "compose up";
const LOGS: &str = "compose logs";

/// Engine and target used for Compose and its underlying runtime commands.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ComposeTarget {
    /// Docker, including an explicit remote host or context.
    Docker(Docker),
    /// nerdctl, either direct or in a Colima profile.
    Nerdctl(Nerdctl),
}

impl From<Docker> for ComposeTarget {
    fn from(engine: Docker) -> Self {
        Self::Docker(engine)
    }
}

impl From<Nerdctl> for ComposeTarget {
    fn from(engine: Nerdctl) -> Self {
        Self::Nerdctl(engine)
    }
}

/// Caller-supplied Compose model and engine target.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ComposeSpec {
    /// Explicit Compose project name.
    pub project: String,
    /// Ordered Compose files, readable by the client. An empty list supports
    /// engine-level inventory through [`Compose::ps`].
    pub files: Vec<PathBuf>,
    /// Compose project directory, inside the VM for Colima. Relative file
    /// paths resolve from here; otherwise they resolve from the caller's directory.
    /// Docker and nerdctl use it for project-relative paths and `.env` lookup.
    pub working_dir: Option<PathBuf>,
    /// Interpolation overrides, delivered through the client environment.
    pub env: Environment,
    /// Ordered interpolation files. nerdctl 2.3.1 accepts one file.
    pub env_files: Vec<PathBuf>,
    /// Compose profiles to enable.
    pub profiles: Vec<String>,
    /// Additional labels required before managed container or volume cleanup.
    /// Set these in the supplied Compose model. Compose adds the project label.
    pub ownership_labels: BTreeMap<String, String>,
    /// Engine and context for all operations.
    pub target: ComposeTarget,
}

impl ComposeSpec {
    /// Build a spec with explicit files and no interpolation or profile overrides.
    pub fn new(
        target: impl Into<ComposeTarget>,
        project: impl Into<String>,
        files: Vec<PathBuf>,
    ) -> Self {
        Self {
            project: project.into(),
            files,
            working_dir: None,
            env: Environment::default(),
            env_files: Vec::new(),
            profiles: Vec::new(),
            ownership_labels: BTreeMap::new(),
            target: target.into(),
        }
    }
}

/// Image pull policy for a Compose activation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullPolicy {
    /// Leave the decision to the Compose model and engine defaults.
    #[default]
    Default,
    /// Try to pull even if an image is already present.
    Always,
    /// Pull only images missing from the engine.
    Missing,
    /// Use local images.
    Never,
}

impl PullPolicy {
    fn flag(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Always => Some("--pull=always"),
            Self::Missing => Some("--pull=missing"),
            Self::Never => Some("--pull=never"),
        }
    }
}

/// Options for starting a project.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct UpOptions<'observer> {
    /// Leave services running when the Compose client exits.
    pub detached: bool,
    /// Build images before starting containers.
    pub build: bool,
    /// Image pull policy.
    pub pull: PullPolicy,
    /// Remove containers whose services are absent from the model.
    pub remove_orphans: bool,
    /// Recreate containers even when their configuration is unchanged.
    pub force_recreate: bool,
    /// Skip dependencies on Docker. Preparing a nerdctl activation with this
    /// option returns [`Error::InvalidSpec`].
    pub no_deps: bool,
    /// Select services. An empty list selects the project.
    pub services: Vec<String>,
    /// Observe raw lines during [`Compose::up`]. The callback runs synchronously
    /// and should return promptly. Output may contain workload data.
    pub on_output_line: Option<&'observer OutputLineCallback<'observer>>,
    /// Cancel [`Compose::up`] and reap the client process group when set.
    pub stop_requested: Option<&'observer AtomicBool>,
}

/// A raw Compose line without its terminator. Lines over 16 KiB are skipped.
pub type OutputLineCallback<'observer> = dyn Fn(OutputStream, &[u8]) + 'observer;

impl fmt::Debug for UpOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpOptions")
            .field("detached", &self.detached)
            .field("build", &self.build)
            .field("pull", &self.pull)
            .field("remove_orphans", &self.remove_orphans)
            .field("force_recreate", &self.force_recreate)
            .field("no_deps", &self.no_deps)
            .field("services", &self.services)
            .field("stop_requested", &self.stop_requested)
            .finish_non_exhaustive()
    }
}

/// Options for dismantling a project.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct DownOptions {
    /// Remove the Compose-managed volumes as well.
    pub remove_volumes: bool,
    /// Remove containers whose services are absent from the model.
    pub remove_orphans: bool,
    /// Engine stop grace in seconds. The caller's outer deadline still applies.
    pub grace_secs: Option<u32>,
}

/// Options for reading service logs.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LogsOptions {
    /// Last N lines per container. The default delegates to the engine.
    pub tail: Option<u64>,
    /// Services to include. An empty list selects the project.
    pub services: Vec<String>,
    /// Include engine timestamps.
    pub timestamps: bool,
    /// Continue reading logs as they arrive, up to the invocation deadline.
    pub follow: bool,
}

/// Options for a Compose kill, defaulting to SIGKILL for the project.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct KillOptions {
    /// Engine signal name or number. The default is SIGKILL.
    pub signal: Option<String>,
    /// Select services. An empty list selects the project.
    pub services: Vec<String>,
}

/// An exec in a Compose service, non-interactive by default.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ExecSpec {
    /// Service to select.
    pub service: String,
    /// Executable and arguments. Supply sensitive values in the environment.
    pub argv: Vec<OsString>,
    /// Workload environment overrides. Compose argv carries only the keys.
    pub env: Environment,
    /// Working directory inside the container.
    pub workdir: Option<PathBuf>,
    /// Container user or UID, optionally with a group or GID.
    pub user: Option<String>,
    /// Keep the container's stdin open. Configure client input on the invocation.
    pub interactive: bool,
    /// Request a container pseudo-terminal. Some engines require terminal input.
    pub tty: bool,
    /// Resolve these names from the client environment. Values stay out of argv.
    pub passthrough_env_names: Vec<String>,
}

impl ExecSpec {
    /// Select a service and command with no extra environment.
    pub fn new(service: impl Into<String>, argv: Vec<OsString>) -> Self {
        Self {
            service: service.into(),
            argv,
            env: Environment::default(),
            workdir: None,
            user: None,
            interactive: false,
            tty: false,
            passthrough_env_names: Vec::new(),
        }
    }
}

/// Run operations against one Compose project using a consistent backend.
#[derive(Clone, Debug)]
pub struct Compose {
    spec: ComposeSpec,
}

impl Compose {
    /// Validate the spec without invoking an engine.
    pub fn new(spec: ComposeSpec) -> Result<Self, Error> {
        if !spec
            .project
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            || !spec.project.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte)
            })
        {
            return Err(Error::InvalidSpec("invalid Compose project name"));
        }
        if spec
            .files
            .iter()
            .chain(&spec.env_files)
            .chain(&spec.working_dir)
            .any(|path| path.as_os_str().is_empty() || has_nul(path.as_os_str()))
            || spec
                .files
                .iter()
                .chain(&spec.env_files)
                .any(|path| path.as_os_str() == OsStr::new("-"))
        {
            return Err(Error::InvalidSpec(
                "Compose needs explicit, non-stdin file paths",
            ));
        }
        for profile in &spec.profiles {
            validate_name(profile)?;
        }
        for (key, value) in &spec.ownership_labels {
            validate_label(key, value)?;
            if key == COMPOSE_PROJECT_LABEL && value != &spec.project {
                return Err(Error::InvalidSpec(
                    "Compose project and ownership label disagree",
                ));
            }
        }
        validate_env(&spec.env)?;
        if matches!(spec.target, ComposeTarget::Nerdctl(_)) && spec.env_files.len() > 1 {
            return Err(Error::InvalidSpec(
                "nerdctl Compose accepts only one env file",
            ));
        }
        Ok(Self { spec })
    }

    /// Start a project and relay typed progress while the client runs.
    ///
    /// The callback runs synchronously and should return promptly. An owned
    /// nerdctl name-store conflict can be cleared and retried once within the
    /// same deadline.
    pub fn up(
        &self,
        options: &UpOptions<'_>,
        timeout: Duration,
        mut progress: impl FnMut(ProgressEvent),
    ) -> Result<(), Error> {
        self.up_inner(options, UpMode::Standalone, timeout, &mut progress)
    }

    fn up_inner(
        &self,
        options: &UpOptions<'_>,
        mode: UpMode,
        timeout: Duration,
        progress: &mut impl FnMut(ProgressEvent),
    ) -> Result<(), Error> {
        let budget = Budget::new(timeout, UP)?.with_stop(options.stop_requested);
        let args = self.up_arguments(options, mode)?;
        let (output, conflict) =
            self.observe(&args, budget, UP, progress, options.on_output_line)?;
        // nerdctl 2.3.1 can leave a container in the name store when recreating
        // a service. An environment apply limits destructive recovery to
        // objects verified by its admission inventory. A conflict reported
        // after that inventory can name an object outside it.
        if !output.status.success() && self.is_nerdctl() && mode == UpMode::Standalone {
            if let Some(conflict) = conflict {
                if self.clear_name_conflict(&conflict, budget)? {
                    let (output, _) =
                        self.observe(&args, budget, UP, progress, options.on_output_line)?;
                    return command_result(output, UP).map(drop);
                }
            }
        }
        command_result(output, UP).map(drop)
    }

    /// Prepare one activation attempt. Keep caller-owned files alive until
    /// the invocation's process has been reaped. The caller manages streaming,
    /// cancellation and any retry when using this entry point.
    pub fn up_invocation(
        &self,
        options: &UpOptions<'_>,
        timeout: Duration,
    ) -> Result<Invocation, Error> {
        let args = self.up_arguments(options, UpMode::Standalone)?;
        self.compose(&args, &self.spec.env, Budget::new(timeout, UP)?, UP)
    }

    fn up_arguments(&self, options: &UpOptions<'_>, mode: UpMode) -> Result<Vec<OsString>, Error> {
        // nerdctl 2.3.1 has no up --no-deps and follows dependencies even
        // when services are selected explicitly.
        if options.no_deps && self.is_nerdctl() {
            return Err(Error::InvalidSpec(
                "nerdctl Compose up does not support --no-deps",
            ));
        }
        if mode == UpMode::Preserve && options.force_recreate {
            return Err(Error::InvalidSpec(
                "cannot force recreation in preserve mode",
            ));
        }
        let mut args = vec![OsString::from("up")];
        flag(&mut args, options.detached, "--detach");
        flag(&mut args, options.build, "--build");
        flag(&mut args, options.remove_orphans, "--remove-orphans");
        flag(&mut args, mode == UpMode::Preserve, "--no-recreate");
        flag(&mut args, options.force_recreate, "--force-recreate");
        flag(&mut args, options.no_deps, "--no-deps");
        args.extend(options.pull.flag().map(OsString::from));
        append_services(&mut args, &options.services)?;
        Ok(args)
    }

    /// Signal service containers immediately. Call [`Self::down`] afterwards
    /// to remove the project resources.
    pub fn kill(&self, options: &KillOptions, timeout: Duration) -> Result<(), Error> {
        const OP: &str = "compose kill";
        let mut args = vec!["kill".into()];
        if let Some(signal) = &options.signal {
            validate_name(signal)?;
            args.extend(["--signal".into(), signal.into()]);
        }
        append_services(&mut args, &options.services)?;
        checked_output(
            self.compose(&args, &self.spec.env, Budget::new(timeout, OP)?, OP)?,
            OP,
        )
        .map(drop)
    }

    /// Remove project resources with an optional stop grace.
    pub fn down(&self, options: &DownOptions, timeout: Duration) -> Result<(), Error> {
        self.down_with_progress(options, timeout, |_| {})
    }

    /// Remove project resources and relay recognized teardown progress.
    pub fn down_with_progress(
        &self,
        options: &DownOptions,
        timeout: Duration,
        mut progress: impl FnMut(ProgressEvent),
    ) -> Result<(), Error> {
        const OP: &str = "compose down";
        let budget = Budget::new(timeout, OP)?;
        let mut args = vec![OsString::from("down")];
        flag(&mut args, options.remove_volumes, "--volumes");
        flag(&mut args, options.remove_orphans, "--remove-orphans");
        if let Some(grace) = options.grace_secs {
            if self.is_nerdctl() {
                // nerdctl 2.3.1 supports --timeout on stop, but not on down.
                let stop = ["stop".into(), format!("--timeout={grace}").into()];
                let (output, _) =
                    self.observe(&stop, budget, "compose stop", &mut progress, None)?;
                command_result(output, "compose stop")?;
            } else {
                args.push(format!("--timeout={grace}").into());
            }
        }
        let (output, _) = self.observe(&args, budget, OP, &mut progress, None)?;
        command_result(output, OP).map(drop)
    }

    /// Read service logs. Successful output is raw workload data.
    pub fn logs(&self, options: &LogsOptions, timeout: Duration) -> Result<Output, Error> {
        checked_output(self.logs_invocation(options, timeout)?, LOGS)
    }

    /// Prepare a log reader. Spawn it to stream raw output as it arrives.
    pub fn logs_invocation(
        &self,
        options: &LogsOptions,
        timeout: Duration,
    ) -> Result<Invocation, Error> {
        let mut args = vec![OsString::from("logs"), "--no-color".into()];
        flag(&mut args, options.timestamps, "--timestamps");
        flag(&mut args, options.follow, "--follow");
        if let Some(tail) = options.tail {
            args.push(format!("--tail={tail}").into());
        }
        append_services(&mut args, &options.services)?;
        self.compose(&args, &self.spec.env, Budget::new(timeout, LOGS)?, LOGS)
    }

    /// Prepare an exec. For interactive input use [`Invocation::with_piped_stdin`]
    /// or supply an input file or terminal with [`Invocation::with_input`].
    /// With inline Colima values, use a pipe or regular file so the private
    /// environment frame can precede the workload input.
    pub fn exec_invocation(
        &self,
        request: &ExecSpec,
        timeout: Duration,
    ) -> Result<Invocation, Error> {
        const OP: &str = "compose exec";
        validate_service(&request.service)?;
        if request.argv.first().is_none_or(|arg| arg.is_empty()) {
            return Err(Error::InvalidSpec("Compose exec needs a command"));
        }
        validate_argv(&request.argv)?;
        validate_env(&request.env)?;
        let mut args = vec![
            "exec".into(),
            if request.tty { "-T=false" } else { "-T" }.into(),
        ];
        flag(&mut args, !request.interactive, "--interactive=false");
        if let Some(dir) = &request.workdir {
            if dir.as_os_str().is_empty() || has_nul(dir.as_os_str()) {
                return Err(Error::InvalidSpec("invalid Compose exec working directory"));
            }
            args.extend(["--workdir".into(), dir.as_os_str().into()]);
        }
        if let Some(user) = &request.user {
            if user.is_empty() || user.contains('\0') {
                return Err(Error::InvalidSpec("invalid Compose exec user"));
            }
            args.extend(["--user".into(), user.into()]);
        }
        let mut env = self.spec.env.clone();
        env.0.extend(request.env.0.clone());
        for key in &request.passthrough_env_names {
            if !valid_env_name(key) {
                return Err(Error::InvalidSpec("invalid Compose exec environment name"));
            }
            args.extend(["-e".into(), key.into()]);
            if self.is_colima() && !env.0.contains_key(key) {
                match std::env::var(key) {
                    Ok(value) => {
                        env.0.insert(key.clone(), value);
                    }
                    Err(std::env::VarError::NotPresent) => (),
                    Err(std::env::VarError::NotUnicode(_)) => {
                        return Err(Error::InvalidSpec(
                            "Colima exec environment values must be UTF-8",
                        ));
                    }
                }
            }
        }
        for key in request.env.0.keys() {
            // Both engines resolve a bare --env key from process environment.
            if !request.passthrough_env_names.contains(key) {
                args.extend(["--env".into(), key.into()]);
            }
        }
        args.push(request.service.clone().into());
        args.extend(request.argv.iter().cloned());
        self.compose(&args, &env, Budget::new(timeout, OP)?, OP)
    }

    /// Execute a command in a service. Successful output is raw workload data.
    pub fn exec(&self, request: &ExecSpec, timeout: Duration) -> Result<Output, Error> {
        checked_output(self.exec_invocation(request, timeout)?, "compose exec")
    }

    fn compose(
        &self,
        args: &[OsString],
        env: &Environment,
        budget: Budget<'_>,
        operation: &'static str,
    ) -> Result<Invocation, Error> {
        if self.spec.files.is_empty() {
            return Err(Error::InvalidSpec("Compose command needs explicit files"));
        }
        let mut command = vec![
            "compose".into(),
            "--project-name".into(),
            self.spec.project.clone().into(),
        ];
        if !self.is_nerdctl() {
            command.push("--ansi=never".into());
        }
        // Resolve project inputs before launching so Compose never depends on
        // the engine client's inherited working directory.
        let workdir = self
            .spec
            .working_dir
            .as_deref()
            .map(std::path::absolute)
            .transpose()
            .map_err(|source| Error::Io { operation, source })?;
        if let Some(dir) = &workdir {
            command.extend(["--project-directory".into(), dir.as_os_str().into()]);
        }
        for file in &self.spec.files {
            let path = resolve_compose_path(file, workdir.as_deref(), operation)?;
            command.extend(["--file".into(), path.into_os_string()]);
        }
        for file in &self.spec.env_files {
            let path = resolve_compose_path(file, workdir.as_deref(), operation)?;
            command.extend(["--env-file".into(), path.into_os_string()]);
        }
        for profile in &self.spec.profiles {
            command.extend(["--profile".into(), profile.into()]);
        }
        command.extend_from_slice(args);
        self.prepare(command, env.clone(), None, budget, operation)
    }

    fn runtime(
        &self,
        args: &[&str],
        budget: Budget<'_>,
        operation: &'static str,
    ) -> Result<Invocation, Error> {
        self.prepare(
            args.iter().map(OsString::from).collect(),
            Environment::default(),
            None,
            budget,
            operation,
        )
    }

    fn prepare(
        &self,
        args: Vec<OsString>,
        env: Environment,
        workdir: Option<&Path>,
        budget: Budget<'_>,
        operation: &'static str,
    ) -> Result<Invocation, Error> {
        let timeout = budget.remaining()?;
        match &self.spec.target {
            ComposeTarget::Docker(engine) => {
                let mut command = engine.base_command()?;
                command
                    .args(args)
                    .envs(&env.0)
                    .env("SSH_ASKPASS_REQUIRE", "never");
                if let Some(dir) = workdir {
                    command.current_dir(dir);
                }
                Ok(Invocation::new(command, operation, timeout))
            }
            ComposeTarget::Nerdctl(engine) => {
                let mut request = TransportSpec::new(args, timeout, operation);
                request.workdir = workdir.map(Path::to_path_buf);
                request.env = env;
                engine.prepare_compose_command(request)
            }
        }
    }

    fn observe(
        &self,
        args: &[OsString],
        budget: Budget<'_>,
        operation: &'static str,
        progress: &mut impl FnMut(ProgressEvent),
        raw: Option<&OutputLineCallback<'_>>,
    ) -> Result<(Output, Option<progress::NameConflict>), Error> {
        let mut observer = progress::Observer::new(&self.spec.env, progress, raw);
        let status = self
            .compose(args, &self.spec.env, budget, operation)?
            .observe_output(budget.stop_requested, |stream, chunk| {
                observer.accept(stream, chunk)
            })?;
        Ok(observer.finish(status))
    }

    fn is_nerdctl(&self) -> bool {
        matches!(self.spec.target, ComposeTarget::Nerdctl(_))
    }

    fn is_colima(&self) -> bool {
        matches!(&self.spec.target, ComposeTarget::Nerdctl(engine) if engine.colima_profile().is_some())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpMode {
    Standalone,
    Preserve,
    Reconcile,
}

fn checked_output(invocation: Invocation, operation: &'static str) -> Result<Output, Error> {
    command_result(invocation.capture_with_failure_tail(None)?, operation)
}

fn command_result(output: Output, operation: &'static str) -> Result<Output, Error> {
    if output.status.success() {
        return Ok(output);
    }
    Err(Error::Failed {
        operation,
        status: output.status,
        output: Some(FailureOutput {
            stdout: output.stdout,
            stderr: output.stderr,
        }),
    })
}

fn append_services(args: &mut Vec<OsString>, services: &[String]) -> Result<(), Error> {
    for service in services {
        validate_service(service)?;
        args.push(service.into());
    }
    Ok(())
}

fn validate_service(service: &str) -> Result<(), Error> {
    if service.is_empty()
        || service.starts_with('-')
        || !service
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    {
        return Err(Error::InvalidSpec("invalid Compose service name"));
    }
    Ok(())
}

fn resolve_compose_path(
    path: &Path,
    workdir: Option<&Path>,
    operation: &'static str,
) -> Result<PathBuf, Error> {
    match workdir {
        Some(dir) => Ok(dir.join(path)),
        None => std::path::absolute(path).map_err(|source| Error::Io { operation, source }),
    }
}

fn validate_env(env: &Environment) -> Result<(), Error> {
    if env
        .0
        .iter()
        .any(|(name, value)| !valid_env_name(name) || value.contains('\0'))
    {
        return Err(Error::InvalidSpec(
            "Compose needs portable environment names and NUL-free values",
        ));
    }
    Ok(())
}

fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn flag(args: &mut Vec<OsString>, enabled: bool, name: &str) {
    if enabled {
        args.push(name.into());
    }
}

#[derive(Clone, Copy)]
struct Budget<'cancel> {
    deadline: Instant,
    operation: &'static str,
    stop_requested: Option<&'cancel AtomicBool>,
}

impl<'cancel> Budget<'cancel> {
    fn new(timeout: Duration, operation: &'static str) -> Result<Self, Error> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(Error::InvalidSpec("Compose deadline is out of range"))?;
        Ok(Self {
            deadline,
            operation,
            stop_requested: None,
        })
    }

    fn with_stop(self, stop_requested: Option<&'cancel AtomicBool>) -> Self {
        Self {
            stop_requested,
            ..self
        }
    }

    fn remaining(self) -> Result<Duration, Error> {
        check_cancelled(self.stop_requested, self.operation)?;
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Deadline(self.operation));
        }
        Ok(remaining)
    }

    fn checked_output(
        self,
        invocation: Invocation,
        operation: &'static str,
    ) -> Result<Output, Error> {
        command_result(
            invocation.capture_with_failure_tail(self.stop_requested)?,
            operation,
        )
    }

    fn capped(self, timeout: Duration) -> Result<Self, Error> {
        let cap = Self::new(timeout.min(self.remaining()?), self.operation)?;
        Ok(Self {
            deadline: self.deadline.min(cap.deadline),
            ..self
        })
    }
}
