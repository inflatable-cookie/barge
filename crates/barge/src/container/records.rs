//! Durable leases and their cooperative hold files in the account directory.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{CheckoutLocation, ContainerClass, ContainerLeaseRequest, ContainerOwner};
use crate::state::{publish, validate_name};
use crate::{os, root, Error, Mode, Result};

const DIR: &str = "container-leases";
const SCHEMA: &str = "barge.container-lease/1";

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct LeaseRecord {
    schema: String,
    pub(super) id: String,
    pub(super) profile: String,
    pub(super) project: String,
    pub(super) owner: ContainerOwner,
    pub(super) class: ContainerClass,
    pub(super) hold: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) checkout_location: Option<CheckoutLocation>,
    /// Bumped by every successful renewal, so an operation that read the lease
    /// earlier can tell that its owner renewed it since.
    #[serde(default)]
    pub(super) revision: u64,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub(super) extra: crate::Extra,
}

impl LeaseRecord {
    pub(super) fn new(
        request: &ContainerLeaseRequest,
        checkout_location: Option<CheckoutLocation>,
    ) -> Result<Self> {
        Ok(Self {
            schema: SCHEMA.to_owned(),
            id: root::mint_id()?,
            profile: request.profile.clone(),
            project: request.project.clone(),
            owner: request.owner.clone(),
            class: request.class,
            hold: request.hold,
            checkout_location,
            revision: 0,
            extra: crate::Extra::new(),
        })
    }

    pub(super) fn key(&self) -> (&str, &str) {
        (&self.profile, &self.project)
    }

    pub(super) fn take_hold(&self, state: &Path) -> Result<os::LockHold> {
        let dir = state.join(DIR);
        fs::create_dir_all(&dir).map_err(|error| Error::io("cannot create", &dir, &error))?;
        let path = hold_path(state, &self.id);
        let file = os::open_lock(&path, "cannot open the container hold")?;
        os::flock(&file, Mode::Shared, true)?;
        Ok(os::LockHold::new(file))
    }

    pub(super) fn release_hold(&self, state: &Path, hold: &os::LockHold) -> Result<()> {
        // Unlock the shared file description even if a concurrent fork still
        // has its copy of the descriptor open before exec.
        hold.unlock().map_err(|error| {
            let path = hold_path(state, &self.id);
            Error::io("cannot release the container hold", &path, &error)
        })
    }

    pub(super) fn is_held(&self, state: &Path) -> Result<bool> {
        let path = hold_path(state, &self.id);
        // A record that expects a hold was published with a lock file. Its
        // absence is unknown, as an open descriptor may still hold the lock.
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !self.hold => {
                return Ok(false)
            }
            Err(error) => return Err(Error::io("cannot open the container hold", &path, &error)),
        };
        if !file
            .metadata()
            .map_err(|error| Error::io("cannot inspect the container hold", &path, &error))?
            .is_file()
        {
            return Err(Error::refused("container hold is not a regular file"));
        }
        // Unlock explicitly on return, so a forked child's copy of this
        // descriptor cannot keep the hold reading as held after the probe.
        let hold = os::LockHold::new(file);
        Ok(!os::flock(hold.file(), Mode::Exclusive, false)?)
    }

    pub(super) fn write(&self, state: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| {
            Error::unknown_state(format!("cannot encode container lease: {error}"))
        })?;
        publish(&record_path(state, &self.id), &bytes)
    }
}

fn record_path(state: &Path, id: &str) -> PathBuf {
    state.join(DIR).join(format!("{id}.json"))
}

fn hold_path(state: &Path, id: &str) -> PathBuf {
    state.join(DIR).join(format!("{id}.lock"))
}

fn read(state: &Path, id: &str) -> Result<LeaseRecord> {
    let path = record_path(state, id);
    let bytes = fs::read(&path).map_err(|error| Error::io("cannot read", &path, &error))?;
    let invalid = |message| Error::unknown_state(format!("invalid {}: {message}", path.display()));
    let lease: LeaseRecord =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    if lease.schema != SCHEMA || lease.id != id || !root::valid_id(id) {
        return Err(invalid("schema or lease ID does not match".to_owned()));
    }
    validate_name("container profile", &lease.profile)
        .and_then(|()| validate_name("container project", &lease.project))
        .and_then(|()| lease.owner.validate())
        .map_err(|error| invalid(error.to_string()))?;
    Ok(lease)
}

pub(super) fn directory_exists(state: &Path) -> Result<bool> {
    let dir = state.join(DIR);
    dir.try_exists()
        .map_err(|error| Error::io("cannot inspect", &dir, &error))
}

pub(super) fn all(state: &Path) -> Result<Vec<LeaseRecord>> {
    let dir = state.join(DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io("cannot list", &dir, &error)),
    };
    let mut leases = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| Error::io("cannot list", &dir, &error))?
            .path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| {
                Error::unknown_state(format!("invalid container lease path {}", path.display()))
            })?;
        leases.push(read(state, id)?);
    }
    let mut keys = BTreeSet::new();
    for lease in &leases {
        if !keys.insert(lease.key()) {
            return Err(Error::unknown_state(format!(
                "multiple leases for container project {} in profile {}",
                lease.project, lease.profile
            )));
        }
    }
    leases.sort_unstable_by(|left, right| left.key().cmp(&right.key()));
    Ok(leases)
}

pub(super) fn remove(state: &Path, id: &str) -> Result<()> {
    remove_file(&record_path(state, id))?;
    // The sidecar protects only this ID. An interrupted removal can leave it
    // behind without affecting a later reservation.
    let _ = remove_file(&hold_path(state, id));
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io("cannot remove", path, &error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn explicit_release_unlocks_even_with_a_duplicate_descriptor() {
        let state = TempDir::new("container-unlock").unwrap();
        let request = ContainerLeaseRequest {
            profile: "test-profile".to_owned(),
            project: "test-project".to_owned(),
            owner: ContainerOwner::Checkout(state.path().to_path_buf()),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        };
        let record = LeaseRecord::new(&request, None).unwrap();
        let hold = record.take_hold(state.path()).unwrap();
        let inherited = hold.file().try_clone().unwrap();
        assert!(record.is_held(state.path()).unwrap());
        record.release_hold(state.path(), &hold).unwrap();
        drop(hold);
        assert!(!record.is_held(state.path()).unwrap());
        drop(inherited);
    }

    #[test]
    fn dropping_the_hold_releases_it_despite_a_duplicate_descriptor() {
        let state = TempDir::new("container-drop").unwrap();
        let request = ContainerLeaseRequest {
            profile: "test-profile".to_owned(),
            project: "test-project".to_owned(),
            owner: ContainerOwner::Checkout(state.path().to_path_buf()),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        };
        let record = LeaseRecord::new(&request, None).unwrap();
        let hold = record.take_hold(state.path()).unwrap();
        let inherited = hold.file().try_clone().unwrap();
        assert!(record.is_held(state.path()).unwrap());
        // No explicit release: dropping the lease's hold must unlock, or the
        // duplicate (a forked child's pre-exec copy) keeps it held.
        drop(hold);
        assert!(
            !record.is_held(state.path()).unwrap(),
            "a duplicate descriptor kept the container hold after drop"
        );
        drop(inherited);
    }
}
