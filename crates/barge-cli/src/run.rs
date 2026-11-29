//! Platform placement, remote execution and logs.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use barge::run::{
    DenyReason, DisplayUnavailable, Fallback, LogRef, MachineEndReason, Resolution, RunPreview,
    RunRequest,
};
use barge::{Barge, Error, ErrorKind, Result};
use barge_machine::{fetch_log, fetch_output, run_remote_with_cancel, OutputSelector, RunEvent};
use serde_json::json;

use crate::machine::machine_error;
use crate::output::document;

pub(crate) fn run(arguments: &[String], json: bool) -> Result<()> {
    match arguments {
        [command] if command == "resolve" => resolve(json),
        [command] if command == "remote" => remote(json),
        [command, reference] if command == "log" && !json => log(reference),
        [command, reference, path, dest] if command == "output" => {
            output(reference, path, dest, json)
        }
        [command] if command == "status" => status(json),
        _ => Err(Error::usage(
            "use run resolve, run remote, run log, run output or run status",
        )),
    }
}

fn read_request() -> Result<RunRequest> {
    serde_json::from_reader(std::io::stdin().lock())
        .map_err(|error| Error::usage(format!("cannot read run request from stdin: {error}")))
}

fn resolve(json: bool) -> Result<()> {
    let request = read_request()?;
    let preview = Barge::open_read_only()?.run_preview(&request)?;
    if json {
        return document(
            "barge.run-resolution/1",
            vec![("resolution", json!(preview))],
        );
    }
    match preview {
        RunPreview::LocalDisplay => println!("local display"),
        RunPreview::LocalNative => println!("local native"),
        RunPreview::LocalContainer { profile } => println!("local container profile {profile}"),
        RunPreview::Remote { machine } => println!("remote machine {machine}"),
        RunPreview::Denied { reason } => match reason {
            DenyReason::NoDisplayAvailable { detail } => {
                let why = match detail {
                    DisplayUnavailable::HostLocked => "host locked",
                    DisplayUnavailable::HostBusy => "host busy",
                    DisplayUnavailable::NoDisplayTarget => "no display target available",
                };
                println!("denied: no display available ({why})");
            }
            DenyReason::NoMatchingPlatform => println!("denied: no matching platform"),
            DenyReason::UnmetCapability => println!("denied: unmet capability"),
            DenyReason::FallbackForbidden => println!("denied: local fallback forbidden"),
            DenyReason::MachinesFull => println!("denied: matching remote machines are full"),
            DenyReason::MachinesHeld => println!("denied: matching remote machines are held"),
            DenyReason::ProfileFull {
                profile,
                active,
                max,
            } => {
                println!("denied: profile {profile} is full ({active}/{max} slots)")
            }
        },
        _ => return Err(Error::unsupported("unrecognised run resolution")),
    }
    Ok(())
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

fn remote(json: bool) -> Result<()> {
    let mut request = read_request()?;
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
    let lease = match barge.run_resolve(&request, None, &mut |_| {})? {
        Resolution::Remote { lease } => lease,
        Resolution::Denied { reason } => {
            return Err(Error::refused(format!(
                "remote placement denied: {reason:?}"
            )));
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
        println!("{}: {:?}", result.machine, result.outcome);
        if !result.log.location.is_empty() {
            println!("{}", json!(result.log));
        }
        for record in &result.outputs {
            println!("{}", json!(record));
        }
        Ok(())
    }
}

fn write_event(event: RunEvent) {
    let mut stderr = std::io::stderr().lock();
    let _ = match event {
        RunEvent::Stage(stage) => writeln!(stderr, "barge: {stage:?}"),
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
        println!(
            "{} slot {}: {} (lease {}, {state})",
            lease.machine, lease.slot, lease.repo, lease.id
        );
    }
    Ok(())
}
