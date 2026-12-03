//! Shared argument validation, private env-file staging (K12), and control
//! command helpers used by engine adapters.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Seek, Write};
use std::process::{Command, ExitStatus};
use std::time::Duration;

use crate::mount_spec::MountSpec;
use crate::{ContainerFilter, ContainerSpec, Environment, Error, Network};

pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);

/// Whether one environment entry can round-trip safely through an engine's
/// line-oriented `--env-file`.
pub(crate) fn env_file_supports(key: &str, value: &str) -> bool {
    !key.is_empty()
        && !key.starts_with([' ', '\t', '#'])
        && !key.contains(['=', '\0', '\n', '\r'])
        && !value.contains(['\0', '\n'])
        && !value.ends_with('\r')
        // Keep below the 64 KiB line scanner token limit used by OCI CLIs.
        && key.len().saturating_add(value.len()) < 65_534
}

/// Stage workload environment variables into an unnamed 0600 temporary file
/// passed over stdin (`--env-file /dev/stdin`).
///
/// K12: secret values never appear in argv, `Debug`, or `Display` diagnostics,
/// and the unlinked file cannot be left behind on disk after a crash.
pub(crate) fn stage_env_file(env: &Environment) -> Result<File, Error> {
    if !env
        .0
        .iter()
        .all(|(key, value)| env_file_supports(key, value))
    {
        return Err(Error::InvalidSpec(
            "environment cannot be represented in an engine env file",
        ));
    }
    let io = |source| Error::Io {
        operation: "stage container environment",
        source,
    };
    let mut file = tempfile::tempfile().map_err(io)?;
    for (key, value) in &env.0 {
        writeln!(file, "{key}={value}").map_err(io)?;
    }
    file.rewind().map_err(io)?;
    Ok(file)
}

pub(crate) fn validate_image(image: &str) -> Result<(), Error> {
    if image.is_empty() || image.starts_with('-') || image.contains('\0') {
        Err(Error::InvalidSpec("a local image reference is required"))
    } else {
        Ok(())
    }
}

pub(crate) fn validate_name(name: &str) -> Result<(), Error> {
    if !name
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(Error::InvalidSpec("invalid container name"));
    }
    Ok(())
}

pub(crate) fn validate_label(key: &str, value: &str) -> Result<(), Error> {
    if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
        return Err(Error::InvalidSpec("invalid container label"));
    }
    Ok(())
}

pub(crate) fn validate_argv(argv: &[std::ffi::OsString]) -> Result<(), Error> {
    if argv.iter().any(|arg| has_nul(arg.as_os_str())) {
        return Err(Error::InvalidSpec("container arguments cannot contain NUL"));
    }
    Ok(())
}

pub(crate) fn append_oci_run_flags(
    command: &mut Command,
    spec: &ContainerSpec,
) -> Result<Option<File>, Error> {
    validate_image(&spec.image)?;
    if let Some(name) = spec.name.as_deref() {
        validate_name(name)?;
    }
    validate_argv(&spec.argv)?;
    if let Some(user) = spec.user.as_deref() {
        if user.is_empty() || user.contains('\0') {
            return Err(Error::InvalidSpec("invalid container user"));
        }
    }
    if let Some(workdir) = spec.workdir.as_deref() {
        if workdir.as_os_str().is_empty() || has_nul(workdir.as_os_str()) {
            return Err(Error::InvalidSpec("invalid container workdir"));
        }
    }
    for (key, value) in &spec.labels {
        validate_label(key, value)?;
    }
    let rendered_mounts: Vec<std::ffi::OsString> = spec
        .mounts
        .iter()
        .map(|mount| {
            MountSpec::try_from(mount)
                .map(|parsed| parsed.render_volume_flag())
                .map_err(|_| Error::InvalidSpec("invalid container mount specification"))
        })
        .collect::<Result<_, _>>()?;

    command.arg("run");
    if spec.remove_on_exit {
        command.arg("--rm");
    }
    if spec.init {
        command.arg("--init");
    }
    match spec.network {
        Network::Default => {}
        Network::Host => {
            command.arg("--network=host");
        }
        Network::None => {
            command.arg("--network=none");
        }
    }
    if spec.disable_selinux_labels {
        command.arg("--security-opt=label=disable");
    }
    if spec.clear_entrypoint {
        command.arg("--entrypoint=");
    }
    if let Some(name) = &spec.name {
        command.args(["--name", name]);
    }
    if let Some(path) = &spec.workdir {
        command.arg("--workdir").arg(path);
    }
    if let Some(user) = &spec.user {
        command.args(["--user", user]);
    }
    for (key, value) in &spec.labels {
        command.arg(format!("--label={key}={value}"));
    }
    if let Some(bytes) = spec.limits.memory_bytes {
        command.arg(format!("--memory={bytes}b"));
    }
    if let Some(percent) = spec.limits.cpu_percent {
        command.arg(format!("--cpus={}.{:02}", percent / 100, percent % 100));
    }
    if let Some(processes) = spec.limits.processes {
        command.arg(format!("--pids-limit={processes}"));
    }
    for mount_flag in rendered_mounts {
        command.arg("--volume").arg(mount_flag);
    }
    command.arg("--pull=never");
    let input = if spec.env.0.is_empty() {
        None
    } else {
        command.args(["--env-file", "/dev/stdin"]);
        Some(stage_env_file(&spec.env)?)
    };
    command.arg(&spec.image).args(&spec.argv);
    Ok(input)
}

pub(crate) fn filter_expression(filter: ContainerFilter<'_>) -> Result<String, Error> {
    match filter {
        ContainerFilter::Name(name) => {
            validate_name(name)?;
            // A dot is legal in a container name and is special in regex filters.
            Ok(format!("name=^{}$", name.replace('.', "\\.")))
        }
        ContainerFilter::Label { key, value } => {
            validate_label(key, value)?;
            Ok(format!("label={key}={value}"))
        }
    }
}

pub(crate) fn require_success(operation: &'static str, status: ExitStatus) -> Result<(), Error> {
    if status.success() {
        Ok(())
    } else {
        Err(Error::Failed { operation, status })
    }
}

pub(crate) fn parse_non_empty_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn parse_first_non_empty_line(
    stdout: &str,
    err_msg: &'static str,
) -> Result<String, Error> {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .ok_or(Error::InvalidOutput(err_msg))
}

pub(crate) fn has_nul(value: &OsStr) -> bool {
    value.as_encoded_bytes().contains(&0)
}
