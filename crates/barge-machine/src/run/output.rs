//! Fetching a collected output of a remote run. The bytes go through a
//! temporary file beside the destination and appear there only once they match
//! the size and digest `barged` recorded.

use std::io::{Read, Write};
use std::path::Path;

use barge::run::{LogRef, OutputStatus};
use sha2::{Digest, Sha256};

use super::{machine_link, run_reference};
use crate::daemon::RunFile;
use crate::{
    auth, Error, ErrorKind, Registry, Result, RunFinishResponse, RUN_FINISH_RESPONSE_SCHEMA,
};

const OUTPUT_PATH: &str = "/v1/runs/outputs/";
const COPY_CHUNK: usize = 64 * 1024;

/// Which declared output to fetch: its position in the run's `outputs`, or the
/// path it was declared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSelector<'a> {
    /// The zero-based position in the run's declared outputs.
    Index(usize),
    /// The path the output was declared with.
    Path(&'a str),
}

/// A collected output written to the caller's destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedOutput {
    /// The output's position in the run's declared outputs.
    pub index: usize,
    /// The collected size, which matched the recorded size.
    pub bytes: u64,
    /// `sha256:` and the hex digest of the bytes written.
    pub sha256: String,
}

/// Fetch a remote run's collected output to `dest`. The run is named by its
/// log reference, as [`fetch_log`] takes it. The bytes are checked against the
/// size and digest `barged` recorded, and the file appears at `dest` only once
/// they match.
pub fn fetch_output(
    run: &LogRef,
    output: OutputSelector<'_>,
    dest: &Path,
) -> Result<FetchedOutput> {
    Registry::discover()?.fetch_output(run, output, dest)
}

impl Registry {
    /// Fetch and verify a collected output using this account's registry.
    pub fn fetch_output(
        &self,
        run: &LogRef,
        output: OutputSelector<'_>,
        dest: &Path,
    ) -> Result<FetchedOutput> {
        fetch_verified_output(
            run,
            output,
            dest,
            |name, path| {
                let (_, link) = machine_link(self, name)?;
                link.run(|client| client.run_get(path, RUN_FINISH_RESPONSE_SCHEMA))
                    .map(|reached| reached.value)
            },
            |name, path| {
                let (_, link) = machine_link(self, name)?;
                link.run(|client| client.run_get_file(path))
                    .map(|reached| reached.value)
            },
        )
    }
}

pub(super) fn fetch_verified_output(
    run: &LogRef,
    output: OutputSelector<'_>,
    dest: &Path,
    fetch_result: impl FnOnce(&str, &str) -> Result<RunFinishResponse>,
    fetch_file: impl FnOnce(&str, &str) -> Result<RunFile>,
) -> Result<FetchedOutput> {
    let (name, id) = run_reference(run)?;
    let (index, declared) = match output {
        OutputSelector::Index(index) => (index, None),
        OutputSelector::Path(path) => {
            let finished = fetch_result(name, &format!("/v1/runs/{id}/result"))?;
            if finished.request_id != id {
                return Err(Error::new(
                    ErrorKind::UnknownState,
                    "daemon returned a mismatched run result",
                ));
            }
            let index = finished
                .result
                .outputs
                .iter()
                .position(|record| record.path == path)
                .ok_or_else(|| Error::usage(format!("run declared no output {path:?}")))?;
            let record = finished.result.outputs[index].clone();
            if record.status != OutputStatus::Collected {
                return Err(Error::not_found(format!(
                    "output {path:?} was not collected: {}",
                    status_name(record.status)
                )));
            }
            (index, Some(record))
        }
    };

    let file = fetch_file(name, &format!("{OUTPUT_PATH}{id}/{index}"))?;
    if let Some(record) = &declared {
        if record.bytes != Some(file.length)
            || record.sha256.as_deref() != Some(file.sha256.as_str())
        {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "remote output does not match its run record",
            ));
        }
    }

    let dir = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // Written beside `dest` and renamed only once verified, so a failed or
    // corrupt transfer leaves nothing at `dest`. Dropping the temporary file
    // removes it.
    let mut temp = tempfile::Builder::new()
        .prefix(".barge-output-")
        .tempfile_in(dir)
        .map_err(|error| {
            Error::new(
                ErrorKind::Io,
                format!("cannot create temporary file: {error}"),
            )
        })?;
    let digest = copy_verified(file.body, file.length, temp.as_file_mut())?;
    if digest != file.sha256 {
        return Err(Error::new(
            ErrorKind::UnknownState,
            "remote output does not match its recorded digest",
        ));
    }
    set_output_mode(temp.as_file())?;
    temp.persist(dest).map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!("cannot place output at {}: {}", dest.display(), error.error),
        )
    })?;
    Ok(FetchedOutput {
        index,
        bytes: file.length,
        sha256: digest,
    })
}

/// Copies exactly `length` bytes, hashing them as they pass. A stream that
/// runs past the recorded size stops at the first chunk beyond it.
fn copy_verified(mut body: impl Read, length: u64, out: &mut impl Write) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut copied = 0_u64;
    let mut chunk = vec![0_u8; COPY_CHUNK];
    loop {
        let read = body.read(&mut chunk).map_err(|error| {
            Error::after_response(
                ErrorKind::Unreachable,
                format!("cannot read output stream: {error}"),
            )
        })?;
        if read == 0 {
            break;
        }
        copied += read as u64;
        if copied > length {
            return Err(Error::new(
                ErrorKind::UnknownState,
                "remote output is longer than its recorded size",
            ));
        }
        hasher.update(&chunk[..read]);
        out.write_all(&chunk[..read])
            .map_err(|error| Error::new(ErrorKind::Io, format!("cannot write output: {error}")))?;
    }
    if copied != length {
        return Err(Error::new(
            ErrorKind::UnknownState,
            "remote output ended before its recorded size",
        ));
    }
    Ok(format!("sha256:{}", auth::hex(&hasher.finalize())))
}

#[cfg(unix)]
fn set_output_mode(file: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Temporary files are private; a fetched output takes the usual file mode.
    file.set_permissions(std::fs::Permissions::from_mode(0o644))
        .map_err(|error| Error::new(ErrorKind::Io, format!("cannot set output mode: {error}")))
}

#[cfg(not(unix))]
fn set_output_mode(_file: &std::fs::File) -> Result<()> {
    Ok(())
}

fn status_name(status: OutputStatus) -> &'static str {
    match status {
        OutputStatus::Collected => "collected",
        OutputStatus::Missing => "missing",
        OutputStatus::TooLarge => "too_large",
        OutputStatus::NotRegular => "not_regular",
        OutputStatus::OutsideTree => "outside_tree",
        OutputStatus::Unreadable => "unreadable",
        OutputStatus::Unknown => "unknown",
    }
}
