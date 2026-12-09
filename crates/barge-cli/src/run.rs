//! Platform placement, remote execution and logs.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use barge::run::{
    validate_cwd, Fallback, LogRef, MachineEndReason, PlatformRequirement, Resolution, RunRequest,
};
use barge::{Barge, Error, ErrorKind, Result};
use barge_machine::{
    fetch_log, fetch_output, run_preview, run_remote_with_cancel, run_resolve, OutputSelector,
    RunEvent,
};
use serde_json::json;

use crate::machine::machine_error;
use crate::output::document;
use crate::usage::known_command;

pub(crate) fn run(arguments: &[String], json: bool) -> Result<()> {
    let (flags, arguments) = take_flags(arguments)?;
    let path = ["run", arguments.first().map_or("", String::as_str)];
    let public_args = if known_command(&path) {
        arguments.as_slice()
    } else {
        &[]
    };
    match public_args {
        [command] if command == "resolve" => resolve(json, flags),
        [command] if command == "remote" => remote(json, flags),
        [command] if command == "targets" && flags.platform.is_none() && flags.cwd.is_none() => {
            targets(json)
        }
        _ if flags.platform.is_some() => Err(Error::usage(
            "--platform applies to run resolve and run remote",
        )),
        _ if flags.cwd.is_some() => {
            Err(Error::usage("--cwd applies to run resolve and run remote"))
        }
        [command, _] if command == "log" && json => {
            Err(Error::usage("run log does not support --json"))
        }
        [command, reference] if command == "log" => log(reference),
        [command, reference, path, dest] if command == "output" => {
            output(reference, path, dest, json)
        }
        [command] if command == "status" => status(json),
        [command, id] if command == "return" => return_lease(id, json),
        _ => Err(Error::usage(
            "use run resolve, run remote, run targets, run log, run output, run status or run return",
        )),
    }
}

fn targets(json: bool) -> Result<()> {
    let barge = Barge::open_read_only()?;
    let targets = barge.run_targets()?;
    if json {
        let data = serde_json::to_value(targets).map_err(|error| {
            Error::unknown_state(format!("cannot serialize run targets: {error}"))
        })?;
        return document("barge.run-targets/1", vec![("targets", data)]);
    }

    let Some(targets) = targets else {
        println!("run-targets.json is absent");
        return Ok(());
    };
    println!(
        "{:<17} {:<22} {:<20} {:>4}  details",
        "kind", "name", "platform", "max"
    );
    println!(
        "{:<17} {:<22} {:<20} {:>4}  display={}",
        "host",
        "host",
        "—",
        "—",
        if targets.host_display() { "yes" } else { "no" }
    );
    for target in targets.remote_targets() {
        let capabilities = target.capabilities();
        let relay = match target.git_relay_enabled() {
            Some(true) => "enabled",
            Some(false) => "disabled",
            None => "default",
        };
        println!(
            "{:<17} {:<22} {:<20} {:>4}  display_only={} git_relay={} cores={} memory={}GiB gpu={} vram={}GiB display={}",
            "remote",
            target.machine(),
            target.platform(),
            target.max(),
            target.display_only(),
            relay,
            capabilities.cores(),
            capabilities.memory_gib(),
            capabilities.gpu(),
            capabilities.vram_gib(),
            capabilities.display()
        );
    }
    for target in targets.local_container_targets() {
        println!(
            "{:<17} {:<22} {:<20} {:>4}  local container",
            "container",
            target.name(),
            target.platforms().join(", "),
            "—"
        );
    }
    for target in targets.skipped_remote_targets() {
        println!(
            "{:<17} {:<22} {:<20} {:>4}  {}",
            "skipped remote",
            target.machine(),
            "—",
            "—",
            target.note()
        );
    }
    if targets.remote_targets().is_empty()
        && targets.local_container_targets().is_empty()
        && targets.skipped_remote_targets().is_empty()
    {
        println!("no remote or local container targets");
    }
    Ok(())
}

struct RunFlags {
    platform: Option<PlatformRequirement>,
    cwd: Option<Option<String>>,
}

/// Split `--platform` and `--cwd` options, in either `--opt VALUE` or
/// `--opt=VALUE` form, from the subcommand's arguments.
fn take_flags(arguments: &[String]) -> Result<(RunFlags, Vec<String>)> {
    let mut flags = RunFlags {
        platform: None,
        cwd: None,
    };
    let mut rest = Vec::with_capacity(arguments.len());
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if let Some(value) = take_flag_value(argument, &mut iter, "--platform", "a platform")? {
            if flags
                .platform
                .replace(PlatformRequirement::parse(value)?)
                .is_some()
            {
                return Err(Error::usage("--platform may be given once"));
            }
        } else if let Some(value) = take_flag_value(argument, &mut iter, "--cwd", "a path")? {
            if flags.cwd.replace(validate_cwd(Some(value))?).is_some() {
                return Err(Error::usage("--cwd may be given once"));
            }
        } else {
            rest.push(argument.clone());
        }
    }
    Ok((flags, rest))
}

fn take_flag_value<'a>(
    argument: &'a str,
    iter: &mut std::slice::Iter<'a, String>,
    flag: &str,
    expected: &str,
) -> Result<Option<&'a str>> {
    if argument == flag {
        let value = iter
            .next()
            .ok_or_else(|| Error::usage(format!("{flag} needs {expected}")))?;
        Ok(Some(value.as_str()))
    } else {
        Ok(argument.strip_prefix(&format!("{flag}=")))
    }
}

fn read_request(flags: RunFlags) -> Result<RunRequest> {
    let mut request: RunRequest = serde_json::from_reader(std::io::stdin().lock())
        .map_err(|error| Error::usage(format!("cannot read run request from stdin: {error}")))?;
    request
        .version
        .validate_phases(request.prepare.as_deref(), request.command_offline)?;
    request.cwd = validate_cwd(request.cwd.as_deref())?;
    request.version.validate_submodules(request.submodules)?;
    if let Some(platform) = flags.platform {
        request.set_platform(platform);
    }
    request.validate_image()?;
    if let Some(cwd) = flags.cwd {
        request.cwd = cwd;
    }
    Ok(request)
}

fn resolve(json: bool, flags: RunFlags) -> Result<()> {
    let request = read_request(flags)?;
    let barge = Barge::open_read_only()?;
    let preview = run_preview(&barge, &request)?;
    if json {
        return document(
            "barge.run-resolution/1",
            vec![("resolution", json!(preview))],
        );
    }
    println!("{}", preview.why());
    Ok(())
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

fn remote(json: bool, flags: RunFlags) -> Result<()> {
    let mut request = read_request(flags)?;
    request.fallback = Fallback::RemoteOnly;
    // SAFETY: the handler only writes to an atomic and can run on any thread.
    let handler =
        unsafe { libc::signal(libc::SIGINT, interrupt as *const () as libc::sighandler_t) };
    if handler == libc::SIG_ERR {
        return Err(Error::new(
            ErrorKind::Io,
            format!(
                "cannot handle interrupt: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }

    let barge = Barge::open()?;
    let lease = match run_resolve(&barge, &request, None, &mut |_| {})? {
        Resolution::Remote { lease, .. } => lease,
        Resolution::Denied { why, .. } => {
            return Err(Error::refused(format!("remote placement {why}")));
        }
        _ => {
            return Err(Error::unsupported(
                "remote placement returned a local target",
            ))
        }
    };
    let result = run_remote_with_cancel(&lease, &request, &mut write_event, &INTERRUPTED);
    let id = lease.id().to_owned();
    drop(lease);
    let returned = barge.machine_return(&id);
    let result = result.map_err(machine_error)?;
    returned?;
    if json {
        document("barge.run-result/1", vec![("result", json!(result))])
    } else {
        if let Some(stage) = result.failed_stage {
            println!("{}: {stage:?}: {:?}", result.machine, result.outcome);
        } else {
            println!("{}: {:?}", result.machine, result.outcome);
        }
        if !result.log.location.is_empty() {
            println!("{}", json!(result.log));
        }
        for record in &result.outputs {
            println!("{}", json!(record));
        }
        Ok(())
    }
}

pub(crate) fn write_event(event: RunEvent) {
    let mut stderr = std::io::stderr().lock();
    let _ = match event {
        RunEvent::Stage(stage) => writeln!(stderr, "barge: {stage:?}"),
        RunEvent::Note(message) => writeln!(stderr, "barge: note: {message}"),
        RunEvent::Output { data, .. } => stderr.write_all(&data).and_then(|()| stderr.flush()),
        RunEvent::Uploaded {
            bundle_bytes,
            patch_bytes,
        } => {
            writeln!(
                stderr,
                "barge: uploaded {bundle_bytes} bundle bytes and {patch_bytes} patch bytes"
            )
        }
        RunEvent::UploadedSeed {
            pack_bytes,
            patch_bytes,
        } => writeln!(
            stderr,
            "barge: uploaded {pack_bytes} seed pack bytes and {patch_bytes} patch bytes"
        ),
        RunEvent::UploadedArchive {
            archive_bytes,
            patch_bytes,
        } => {
            writeln!(
                stderr,
                "barge: uploaded {archive_bytes} archive bytes and {patch_bytes} patch bytes"
            )
        }
        _ => Ok(()),
    };
}

fn log(reference: &str) -> Result<()> {
    let reference: LogRef = serde_json::from_str(reference)
        .map_err(|error| Error::usage(format!("invalid log reference JSON: {error}")))?;
    let bytes = fetch_log(&reference).map_err(machine_error)?;
    std::io::stdout()
        .lock()
        .write_all(&bytes)
        .map_err(|error| Error::new(ErrorKind::Io, format!("cannot write run log: {error}")))
}

/// Copy one collected output of a remote run to `dest`. The file appears there
/// only once its bytes match the size and digest barged recorded.
fn output(reference: &str, path: &str, dest: &str, json: bool) -> Result<()> {
    let reference: LogRef = serde_json::from_str(reference)
        .map_err(|error| Error::usage(format!("invalid log reference JSON: {error}")))?;
    let fetched = fetch_output(&reference, OutputSelector::Path(path), Path::new(dest))
        .map_err(machine_error)?;
    if json {
        return document(
            "barge.run-output/1",
            vec![
                ("path", json!(path)),
                ("dest", json!(dest)),
                ("bytes", json!(fetched.bytes)),
                ("sha256", json!(fetched.sha256)),
            ],
        );
    }
    println!("{dest}: {} bytes, {}", fetched.bytes, fetched.sha256);
    Ok(())
}

fn status(json: bool) -> Result<()> {
    let status = Barge::open_read_only()?.machine_status()?;
    if json {
        return document(
            "barge.run-status/1",
            vec![
                ("machine_leases", json!(status.leases)),
                ("machine_holds", json!(status.holds)),
            ],
        );
    }
    if status.leases.is_empty() && status.holds.is_empty() {
        println!("no machine leases or operator holds");
    }
    for hold in status.holds {
        match hold.reason {
            Some(reason) => println!("{} held ({reason})", hold.machine),
            None => println!("{} held", hold.machine),
        }
    }
    for lease in status.leases {
        let state = match lease.ended {
            Some(MachineEndReason::OwnerEnded) => "owner ended",
            Some(MachineEndReason::HoldReleased) => "hold released",
            None => "reserved",
        };
        match lease.cwd.as_deref() {
            Some(cwd) => println!(
                "{} slot {}: {} in {cwd} (lease {}, {state})",
                lease.machine, lease.slot, lease.repo, lease.id
            ),
            None => println!(
                "{} slot {}: {} (lease {}, {state})",
                lease.machine, lease.slot, lease.repo, lease.id
            ),
        }
    }
    Ok(())
}

fn return_lease(id: &str, json: bool) -> Result<()> {
    Barge::open()?.machine_return(id)?;
    if json {
        document("barge.run-return/1", vec![("id", json!(id))])
    } else {
        println!("returned machine lease {id}");
        Ok(())
    }
}
