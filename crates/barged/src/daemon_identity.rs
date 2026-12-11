//! Which logind inhibitors belong to barged itself.
//!
//! barged takes its keep-awake locks from its own process, and logind records
//! the PID of each inhibitor's holder. In workstation mode barged runs as the
//! desk user, so its locks share a UID with that user's own inhibitors, and
//! the `who` string proves nothing: any process can call itself `barged`. The
//! PID is what a lock cannot fake.
//!
//! The daemon records its PID, with the process start time that tells a reused
//! PID apart, in `daemon-identity.json` under its state directory. The presence
//! helper reads that file to recognise the daemon's locks. The daemon's own
//! hand-back check compares against its PID directly.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// File name of the daemon identity under the state directory.
pub const IDENTITY_FILE: &str = "daemon-identity.json";
const SCHEMA: &str = "barge.daemon-identity/1";

/// The running daemon: its PID and the start time of that process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonIdentity {
    pub pid: u32,
    /// Clock ticks since boot at which the process started (`/proc/<pid>/stat`
    /// field 22).
    pub start_ticks: u64,
}

#[derive(Serialize, Deserialize)]
struct Document {
    schema: String,
    pid: u32,
    start_ticks: u64,
}

impl DaemonIdentity {
    /// Whether `pid` is this daemon's process. A later process that reused the
    /// PID has a different start time and does not match.
    pub fn is_process(&self, pid: u32) -> bool {
        pid == self.pid && process_start_ticks(pid) == Some(self.start_ticks)
    }
}

/// Record this process as the daemon in `state_dir`, creating the directory if
/// needed.
pub fn publish(state_dir: &Path) -> Result<()> {
    let pid = std::process::id();
    let start_ticks = process_start_ticks(pid)
        .ok_or_else(|| Error::new("cannot read this process's start time from /proc"))?;
    fs::create_dir_all(state_dir).map_err(|e| {
        Error::new(format!(
            "cannot create state directory {}: {e}",
            state_dir.display()
        ))
    })?;
    let document = Document {
        schema: SCHEMA.to_string(),
        pid,
        start_ticks,
    };
    let mut bytes = serde_json::to_vec_pretty(&document)
        .map_err(|e| Error::new(format!("cannot encode the daemon identity: {e}")))?;
    bytes.push(b'\n');
    crate::state::write_atomic(&state_dir.join(IDENTITY_FILE), &bytes, 0o600)
}

/// The daemon recorded in `state_dir`, or `None` when the file is missing,
/// unreadable or not this schema.
pub fn read(state_dir: &Path) -> Option<DaemonIdentity> {
    let bytes = fs::read(state_dir.join(IDENTITY_FILE)).ok()?;
    let document: Document = serde_json::from_slice(&bytes).ok()?;
    (document.schema == SCHEMA).then_some(DaemonIdentity {
        pid: document.pid,
        start_ticks: document.start_ticks,
    })
}

/// The start time of `pid` in clock ticks since boot, read from `/proc`.
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold spaces or parentheses,
    // so the numbered fields start after the last closing parenthesis. The
    // state is field 3, so starttime (field 22) is the 20th token after it.
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_then_read_recognises_this_process_only() {
        let temp = barge::testing::TempDir::new("barged-daemon-identity").unwrap();
        publish(temp.path()).unwrap();
        let identity = read(temp.path()).expect("identity written");
        assert_eq!(identity.pid, std::process::id());
        assert!(identity.is_process(std::process::id()));
        assert!(!identity.is_process(std::process::id().wrapping_add(1)));
    }

    #[test]
    fn a_reused_pid_with_another_start_time_is_not_the_daemon() {
        let pid = std::process::id();
        let start_ticks = process_start_ticks(pid).unwrap();
        let stale = DaemonIdentity {
            pid,
            start_ticks: start_ticks + 1,
        };
        assert!(!stale.is_process(pid));
    }

    #[test]
    fn a_missing_or_foreign_document_names_no_daemon() {
        let temp = barge::testing::TempDir::new("barged-daemon-identity-missing").unwrap();
        assert_eq!(read(temp.path()), None);
        fs::write(
            temp.path().join(IDENTITY_FILE),
            br#"{"schema":"other/1","pid":7,"start_ticks":9}"#,
        )
        .unwrap();
        assert_eq!(read(temp.path()), None);
        fs::write(temp.path().join(IDENTITY_FILE), b"not json").unwrap();
        assert_eq!(read(temp.path()), None);
    }

    #[test]
    fn this_process_has_a_start_time() {
        assert!(process_start_ticks(std::process::id()).is_some());
        assert_eq!(process_start_ticks(u32::MAX), None);
    }
}
