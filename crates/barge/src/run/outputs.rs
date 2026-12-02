//! Files a remote run declares for collection once its command ends. The
//! declaration, the per-file outcome and the path rules that both ends share.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// A file to collect from a remote run's work tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputSpec {
    /// A path relative to the work tree that names a regular file. It may not
    /// have a leading or trailing `/`, an empty part, or a `.` or `..` part.
    pub path: String,
    /// The largest size collected for this file, in bytes.
    pub max_bytes: u64,
}

/// What became of one declared output. A run's records appear in declaration
/// order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputRecord {
    pub path: String,
    pub status: OutputStatus,
    /// The collected size. Present only when `status` is `collected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// `sha256:` and the hex digest of the collected bytes. Present only when
    /// `status` is `collected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// The per-file outcome. A failed output never changes the run's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStatus {
    /// Copied into the run's retained record, within both caps.
    Collected,
    /// Not there, or the command never ran, so nothing was produced.
    Missing,
    /// Over its own `max_bytes`, or over what remained of the run's total cap.
    TooLarge,
    /// A directory, device, FIFO, socket, or a symlink to one of those.
    NotRegular,
    /// Resolves outside the work tree, through a symlink.
    OutsideTree,
    /// Present but could not be read, or could not be retained.
    Unreadable,
    /// A newer daemon reported a status this client does not know.
    #[serde(other)]
    Unknown,
}

/// One `missing` record for each declared output, for a run whose command
/// never produced them.
pub fn missing_outputs(specs: &[OutputSpec]) -> Vec<OutputRecord> {
    specs
        .iter()
        .map(|spec| OutputRecord {
            path: spec.path.clone(),
            status: OutputStatus::Missing,
            bytes: None,
            sha256: None,
        })
        .collect()
}

/// Checks a request's declared outputs before its run starts. Declaring any
/// output requires `total_max_bytes`, the cap on all collected bytes together.
pub fn validate_outputs(specs: &[OutputSpec], total_max_bytes: Option<u64>) -> Result<()> {
    if specs.is_empty() {
        return Ok(());
    }
    if total_max_bytes.is_none() {
        return Err(Error::usage(
            "declared outputs need outputs_max_bytes, the cap on their total size",
        ));
    }
    let mut seen = BTreeSet::new();
    for spec in specs {
        validate_output_path(&spec.path)?;
        if !seen.insert(spec.path.as_str()) {
            return Err(Error::usage(format!(
                "output path {:?} is declared more than once",
                spec.path
            )));
        }
    }
    Ok(())
}

/// Accepts only a relative path of plain names, with no empty, `.` or `..`
/// part, so its spelling cannot leave the work tree. Symlinks are caught when
/// the file is collected.
pub fn validate_output_path(path: &str) -> Result<()> {
    let plain = !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if plain {
        Ok(())
    } else {
        Err(Error::usage(format!(
            "output path {path:?} must be a relative path inside the work tree, without `..`, `.` or a trailing slash"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(path: &str) -> OutputSpec {
        OutputSpec {
            path: path.to_owned(),
            max_bytes: 10,
        }
    }

    #[test]
    fn only_plain_relative_paths_are_accepted() {
        for path in ["out.bin", "target/release/app", "a/b.txt"] {
            assert!(validate_output_path(path).is_ok(), "{path} should pass");
        }
        for path in [
            "",
            "/etc/passwd",
            "../secret",
            "a/../../secret",
            "./out.bin",
            "a/./b",
            "a//b",
            "dir/",
            "bad\0name",
        ] {
            assert!(validate_output_path(path).is_err(), "{path:?} should fail");
        }
    }

    #[test]
    fn a_total_cap_is_required_when_outputs_are_declared() {
        assert!(validate_outputs(&[], None).is_ok());
        assert!(validate_outputs(&[spec("out.bin")], None).is_err());
        assert!(validate_outputs(&[spec("out.bin")], Some(10)).is_ok());
    }

    #[test]
    fn duplicate_declarations_are_refused() {
        let specs = [spec("out.bin"), spec("receipt.json"), spec("out.bin")];
        assert!(validate_outputs(&specs, Some(100)).is_err());
    }

    #[test]
    fn records_carry_size_and_digest_only_when_collected() {
        let collected = OutputRecord {
            path: "out.bin".to_owned(),
            status: OutputStatus::Collected,
            bytes: Some(3),
            sha256: Some("sha256:abc".to_owned()),
        };
        let value = serde_json::to_value(&collected).unwrap();
        assert_eq!(value["status"], "collected");
        assert_eq!(value["bytes"], 3);

        let missing = missing_outputs(&[spec("out.bin")]);
        let value = serde_json::to_value(&missing[0]).unwrap();
        assert_eq!(value["status"], "missing");
        assert!(value.get("bytes").is_none());
        assert!(value.get("sha256").is_none());
    }
}
