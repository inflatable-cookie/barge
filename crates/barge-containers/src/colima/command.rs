//! Colima argv, the start environment and the macOS platform flags.

use std::path::PathBuf;
use std::process::Command;

/// The argv of one Colima command. A spec holds no secret, and diagnostics
/// use only its static label.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommandSpec {
    /// Executable name, resolved on the caller's PATH.
    pub program: String,
    /// Arguments, in order.
    pub args: Vec<String>,
    /// Static label for diagnostics.
    pub label: &'static str,
    /// Whether a non-zero exit is an answer rather than a failure.
    pub allow_failure: bool,
}

impl CommandSpec {
    pub(super) fn colima(args: Vec<String>, label: &'static str, allow_failure: bool) -> Self {
        Self {
            program: "colima".to_owned(),
            args,
            label,
            allow_failure,
        }
    }

    /// An unconfigured command. Callers that run it must apply their own
    /// deadline. A start must go through `Colima::start_invocation` instead,
    /// which applies the start environment.
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        command
    }
}

/// Check the profile's status. A failed check is an answer, not an error.
pub fn colima_status_command(profile: &str) -> CommandSpec {
    CommandSpec::colima(
        vec![
            "status".to_owned(),
            "--profile".to_owned(),
            profile.to_owned(),
        ],
        "colima status",
        true,
    )
}

/// Stop the profile.
pub fn colima_stop_command(profile: &str) -> CommandSpec {
    CommandSpec::colima(
        vec![
            "stop".to_owned(),
            "--profile".to_owned(),
            profile.to_owned(),
        ],
        "colima stop",
        false,
    )
}

/// Configure a Colima start so its long-lived descendants do not retain a
/// checkout or scratch directory. Runs from `$HOME` when it is a directory,
/// else from `/`, and removes `TMPDIR`, `TMP` and `TEMP`.
pub fn configure_colima_start(command: &mut Command) {
    configure_colima_start_with_home(command, None);
}

pub(super) fn configure_colima_start_with_home(
    command: &mut Command,
    override_home: Option<&std::path::Path>,
) {
    let home = override_home.map(std::path::Path::to_path_buf).or_else(|| {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    command
        .current_dir(start_directory(home))
        .env_remove("TMPDIR")
        .env_remove("TMP")
        .env_remove("TEMP");
}

pub(super) fn start_directory(home: Option<PathBuf>) -> PathBuf {
    #[cfg(unix)]
    let fallback = PathBuf::from("/");
    #[cfg(not(unix))]
    let fallback = std::env::temp_dir();
    home.filter(|path| path.is_dir()).unwrap_or(fallback)
}

/// The macOS-only flags. A VM needs an explicit architecture and type there,
/// and Linux has neither flag.
pub(super) fn append_platform_overrides(
    args: &mut Vec<String>,
    host_os: &str,
    arch: Option<&str>,
    vm_type: Option<&str>,
) {
    if host_os != "macos" {
        return;
    }
    if let Some(arch) = arch.map(str::trim).filter(|value| !value.is_empty()) {
        args.push("--arch".to_owned());
        args.push(arch.to_owned());
    }
    if let Some(vm_type) = vm_type.map(str::trim).filter(|value| !value.is_empty()) {
        args.push("--vm-type".to_owned());
        args.push(vm_type.to_owned());
    }
}
