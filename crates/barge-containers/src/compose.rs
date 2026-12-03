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
use std::path::PathBuf;
use std::process::{ExitStatus, Output};
use std::time::{Duration, Instant};

use crate::cli_support::{has_nul, require_success, validate_argv, validate_label, validate_name};
use crate::parse::COMPOSE_PROJECT_LABEL;
use crate::transport::TransportSpec;
use crate::{Docker, Environment, Error, Invocation, Nerdctl};

pub use inventory::{ComposeContainer, ComposePort, PsScope};
pub use progress::{parse_progress, ProgressEvent, ProgressKind};
pub use teardown::{ManagedStop, StopOutcome};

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
    /// Ordered Compose files. Paths must be readable by the Compose client.
    pub files: Vec<PathBuf>,
    /// Working directory of the Compose client, inside the VM for Colima.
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
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct UpOptions {
    /// Leave services running when the Compose client exits.
    pub detached: bool,
    /// Build images before starting containers.
    pub build: bool,
    /// Image pull policy.
    pub pull: PullPolicy,
    /// Remove containers whose services are absent from the model.
    pub remove_orphans: bool,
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

/// Options for reading a snapshot of service logs.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct LogsOptions {
    /// Last N lines per container. The default delegates to the engine.
    pub tail: Option<u64>,
    /// Services to include. An empty list selects the project.
    pub services: Vec<String>,
    /// Include engine timestamps.
    pub timestamps: bool,
}

/// A non-interactive exec in a Compose service.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ExecSpec {
    /// Service to select.
    pub service: String,
    /// Executable and arguments. Supply sensitive values in the environment.
    pub argv: Vec<OsString>,
    /// Workload environment overrides. Compose argv carries only the keys.
    pub env: Environment,
}

impl ExecSpec {
    /// Select a service and command with no extra environment.
    pub fn new(service: impl Into<String>, argv: Vec<OsString>) -> Self {
        Self {
            service: service.into(),
            argv,
            env: Environment::default(),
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
        if spec.files.is_empty()
            || spec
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
        options: &UpOptions,
        timeout: Duration,
        mut progress: impl FnMut(ProgressEvent),
    ) -> Result<(), Error> {
        self.up_inner(options, UpMode::Standalone, timeout, &mut progress)
    }

    fn up_inner(
        &self,
        options: &UpOptions,
        mode: UpMode,
        timeout: Duration,
        progress: &mut impl FnMut(ProgressEvent),
    ) -> Result<(), Error> {
        const OP: &str = "compose up";
        let budget = Budget::new(timeout, OP)?;
        let mut args = vec![OsString::from("up")];
        flag(&mut args, options.detached, "--detach");
        flag(&mut args, options.build, "--build");
        flag(&mut args, options.remove_orphans, "--remove-orphans");
        flag(&mut args, mode == UpMode::Preserve, "--no-recreate");
        args.extend(options.pull.flag().map(OsString::from));
        let (status, conflict) = self.observe(&args, budget, OP, progress)?;
        // nerdctl 2.3.1 can leave a container in the name store when recreating
        // a service. An environment apply limits destructive recovery to
        // objects verified by its admission inventory. A conflict reported
        // after that inventory can name an object outside it.
        if !status.success() && self.is_nerdctl() && mode == UpMode::Standalone {
            if let Some(conflict) = conflict {
                if self.clear_name_conflict(&conflict, budget)? {
                    let (status, _) = self.observe(&args, budget, OP, progress)?;
                    return require_success(OP, status);
                }
            }
        }
        require_success(OP, status)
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
                let (status, _) = self.observe(&stop, budget, "compose stop", &mut progress)?;
                require_success("compose stop", status)?;
            } else {
                args.push(format!("--timeout={grace}").into());
            }
        }
        let (status, _) = self.observe(&args, budget, OP, &mut progress)?;
        require_success(OP, status)
    }

    /// Read service logs. Successful output is raw workload data.
    pub fn logs(&self, options: &LogsOptions, timeout: Duration) -> Result<Output, Error> {
        const OP: &str = "compose logs";
        let mut args = vec![OsString::from("logs"), "--no-color".into()];
        flag(&mut args, options.timestamps, "--timestamps");
        if let Some(tail) = options.tail {
            args.push(format!("--tail={tail}").into());
        }
        for service in &options.services {
            validate_name(service)?;
            args.push(service.into());
        }
        checked_output(
            self.compose(&args, &self.spec.env, Budget::new(timeout, OP)?, OP)?,
            OP,
        )
    }

    /// Prepare a non-interactive exec. Raw subprocess output may contain
    /// workload data.
    pub fn exec_invocation(
        &self,
        request: &ExecSpec,
        timeout: Duration,
    ) -> Result<Invocation, Error> {
        const OP: &str = "compose exec";
        validate_name(&request.service)?;
        if request.argv.first().is_none_or(|arg| arg.is_empty()) {
            return Err(Error::InvalidSpec("Compose exec needs a command"));
        }
        validate_argv(&request.argv)?;
        validate_env(&request.env)?;
        let mut args = vec!["exec".into(), "-T".into(), "--interactive=false".into()];
        for key in request.env.0.keys() {
            // Both engines resolve a bare --env key from process environment.
            args.extend(["--env".into(), key.into()]);
        }
        args.push(request.service.clone().into());
        args.extend(request.argv.iter().cloned());
        let mut env = self.spec.env.clone();
        env.0.extend(request.env.0.clone());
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
        budget: Budget,
        operation: &'static str,
    ) -> Result<Invocation, Error> {
        let mut command = vec![
            "compose".into(),
            "--project-name".into(),
            self.spec.project.clone().into(),
        ];
        if !self.is_nerdctl() {
            command.push("--ansi=never".into());
        }
        for file in &self.spec.files {
            command.extend(["--file".into(), file.as_os_str().into()]);
        }
        for file in &self.spec.env_files {
            command.extend(["--env-file".into(), file.as_os_str().into()]);
        }
        for profile in &self.spec.profiles {
            command.extend(["--profile".into(), profile.into()]);
        }
        command.extend_from_slice(args);
        self.prepare(command, env.clone(), budget, operation)
    }

    fn runtime(
        &self,
        args: &[&str],
        budget: Budget,
        operation: &'static str,
    ) -> Result<Invocation, Error> {
        self.prepare(
            args.iter().map(OsString::from).collect(),
            self.spec.env.clone(),
            budget,
            operation,
        )
    }

    fn prepare(
        &self,
        args: Vec<OsString>,
        env: Environment,
        budget: Budget,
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
                if let Some(dir) = &self.spec.working_dir {
                    command.current_dir(dir);
                }
                Ok(Invocation::new(command, operation, timeout))
            }
            ComposeTarget::Nerdctl(engine) => {
                let mut request = TransportSpec::new(args, timeout, operation);
                request.workdir.clone_from(&self.spec.working_dir);
                request.env = env;
                engine.prepare_compose_command(request)
            }
        }
    }

    fn observe(
        &self,
        args: &[OsString],
        budget: Budget,
        operation: &'static str,
        progress: &mut impl FnMut(ProgressEvent),
    ) -> Result<(ExitStatus, Option<progress::NameConflict>), Error> {
        let mut observer = progress::Observer::new(&self.spec.env, progress);
        let status = self
            .compose(args, &self.spec.env, budget, operation)?
            .observe_output(|chunk| observer.accept(chunk))?;
        Ok((status, observer.finish()))
    }

    fn is_nerdctl(&self) -> bool {
        matches!(self.spec.target, ComposeTarget::Nerdctl(_))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpMode {
    Standalone,
    Preserve,
    Reconcile,
}

fn checked_output(invocation: Invocation, operation: &'static str) -> Result<Output, Error> {
    let output = invocation.output()?;
    require_success(operation, output.status)?;
    Ok(output)
}

fn validate_env(env: &Environment) -> Result<(), Error> {
    if env.0.iter().any(|(name, value)| {
        let mut bytes = name.bytes();
        !bytes
            .next()
            .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
            || !bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
            || value.contains('\0')
    }) {
        return Err(Error::InvalidSpec(
            "Compose needs portable environment names and NUL-free values",
        ));
    }
    Ok(())
}

fn flag(args: &mut Vec<OsString>, enabled: bool, name: &str) {
    if enabled {
        args.push(name.into());
    }
}

#[derive(Clone, Copy)]
struct Budget {
    deadline: Instant,
    operation: &'static str,
}

impl Budget {
    fn new(timeout: Duration, operation: &'static str) -> Result<Self, Error> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(Error::InvalidSpec("Compose deadline is out of range"))?;
        Ok(Self {
            deadline,
            operation,
        })
    }

    fn remaining(self) -> Result<Duration, Error> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::Deadline(self.operation));
        }
        Ok(remaining)
    }

    fn capped(self, timeout: Duration) -> Result<Self, Error> {
        let cap = Self::new(timeout.min(self.remaining()?), self.operation)?;
        Ok(Self {
            deadline: self.deadline.min(cap.deadline),
            ..self
        })
    }
}
