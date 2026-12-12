//! Durable slot assignments and operator holds, written under the account lock.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::targets::validate_machine;
use super::RunOwner;
use crate::lease_owner::CheckoutLocation;
use crate::state::publish;
use crate::{os, root, Error, Mode, Result};

const SCHEMA: &str = "barge.machine-leases/1";

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct MachineState {
    schema: String,
    pub(super) machines: BTreeMap<String, MachineRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) host_display: Option<SlotRecord>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub(super) extra: crate::Extra,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct MachineRecord {
    pub(super) hold: Option<HoldRecord>,
    pub(super) slots: BTreeMap<u32, SlotRecord>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub(super) extra: crate::Extra,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct HoldRecord {
    pub(super) reason: Option<String>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub(super) extra: crate::Extra,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct SlotRecord {
    pub(super) repo: String,
    pub(super) lease: Option<LeaseRecord>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub(super) extra: crate::Extra,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct LeaseRecord {
    pub(super) id: String,
    pub(super) owner: RunOwner,
    pub(super) checkout_location: Option<CheckoutLocation>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cwd: Option<String>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub(super) extra: crate::Extra,
}

pub(super) enum Unavailable {
    Full { machine: String },
    Filtered { detail: String },
    Held,
    NoMatch,
}

impl MachineState {
    pub(super) fn exists(state: &Path) -> Result<bool> {
        let path = state.join("machine-leases.json");
        path.try_exists()
            .map_err(|error| Error::io("cannot inspect", &path, &error))
    }

    pub(super) fn read(state: &Path) -> Result<Self> {
        let path = state.join("machine-leases.json");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    schema: SCHEMA.to_owned(),
                    machines: BTreeMap::new(),
                    host_display: None,
                    extra: crate::Extra::new(),
                });
            }
            Err(error) => return Err(Error::io("cannot read", &path, &error)),
        };
        let invalid =
            |message| Error::unknown_state(format!("invalid {}: {message}", path.display()));
        let records: Self =
            serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
        if records.schema != SCHEMA {
            return Err(invalid(format!("expected schema {SCHEMA}")));
        }
        let mut ids = BTreeSet::new();
        for (machine, record) in &records.machines {
            validate_machine(machine).map_err(|error| invalid(error.to_string()))?;
            for lease in record.slots.values().filter_map(|slot| slot.lease.as_ref()) {
                if !root::valid_id(&lease.id) || !ids.insert(&lease.id) {
                    return Err(invalid(format!(
                        "invalid or duplicate lease ID {:?}",
                        lease.id
                    )));
                }
                lease
                    .owner
                    .validate()
                    .map_err(|error| invalid(error.to_string()))?;
                super::validate_cwd(lease.cwd.as_deref())
                    .map_err(|error| invalid(error.to_string()))?;
            }
        }
        if records
            .host_display
            .as_ref()
            .is_some_and(|slot| slot.lease.is_none())
        {
            return Err(invalid("host display slot has no lease".to_owned()));
        }
        if let Some(lease) = records
            .host_display
            .as_ref()
            .and_then(|slot| slot.lease.as_ref())
        {
            if !root::valid_id(&lease.id) || !ids.insert(&lease.id) {
                return Err(invalid(
                    "invalid or duplicate host display lease ID".to_owned(),
                ));
            }
            lease
                .owner
                .validate()
                .map_err(|error| invalid(error.to_string()))?;
            super::validate_cwd(lease.cwd.as_deref())
                .map_err(|error| invalid(error.to_string()))?;
        }
        Ok(records)
    }

    pub(super) fn write(&self, state: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| {
            Error::unknown_state(format!("cannot encode machine leases: {error}"))
        })?;
        publish(&state.join("machine-leases.json"), &bytes)
    }
}

impl LeaseRecord {
    pub(super) fn take_hold(&self, state: &Path) -> Result<os::LockHold> {
        let dir = state.join("machine-lease-holds");
        fs::create_dir_all(&dir).map_err(|error| Error::io("cannot create", &dir, &error))?;
        let path = hold_path(state, &self.id);
        let file = os::open_lock(&path, "cannot open the machine lease hold")?;
        os::flock(&file, Mode::Shared, true)?;
        Ok(os::LockHold::new(file))
    }

    pub(super) fn is_held(&self, state: &Path) -> Result<bool> {
        let path = hold_path(state, &self.id);
        // A missing lock file cannot establish that an open descriptor is gone.
        let file = File::open(&path)
            .map_err(|error| Error::io("cannot open the machine lease hold", &path, &error))?;
        // Unlock explicitly on return, so a forked child's copy of this
        // descriptor cannot keep the hold reading as held after the probe.
        let hold = os::LockHold::new(file);
        Ok(!os::flock(hold.file(), Mode::Exclusive, false)?)
    }
}

pub(super) fn remove_hold(state: &Path, id: &str) {
    // A leftover lock file protects only its old, unique lease ID.
    let _ = fs::remove_file(hold_path(state, id));
}

fn hold_path(state: &Path, id: &str) -> PathBuf {
    state.join("machine-lease-holds").join(format!("{id}.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn dropping_the_hold_releases_it_despite_a_duplicate_descriptor() {
        let state = TempDir::new("machine-lease-drop").unwrap();
        let record = LeaseRecord {
            id: root::mint_id().unwrap(),
            owner: RunOwner::Checkout(state.path().to_path_buf()),
            checkout_location: None,
            display: false,
            cwd: None,
            extra: crate::Extra::new(),
        };
        let hold = record.take_hold(state.path()).unwrap();
        // A child that another thread spawns keeps a copy of every descriptor
        // open at its fork until it execs; a duplicate here is the same.
        let inherited = hold.file().try_clone().unwrap();
        assert!(record.is_held(state.path()).unwrap());
        drop(hold);
        assert!(
            !record.is_held(state.path()).unwrap(),
            "a duplicate descriptor kept the machine lease hold after drop"
        );
        drop(inherited);
    }
}
