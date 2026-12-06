//! Managed stop and removal of explicitly identified retained resources.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;

use crate::cli_support::{require_success, validate_name};
use crate::parse::{
    parse_full_container_id, ContainerLifecycle, ContainerStatus, InspectedContainer,
    COMPOSE_PROJECT_LABEL,
};
use crate::Error;

use super::{checked_output, progress::NameConflict, Budget, Compose};

/// Graceful stage of a managed project stop.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ManagedStop {
    /// Engine stop grace in seconds, passed to Compose.
    pub grace_secs: u32,
    /// Time allowed for Compose before checking for containers to stop by ID.
    /// The overall operation deadline should leave time for that fallback.
    pub graceful_timeout: Duration,
}

impl ManagedStop {
    /// Set the container grace and the Compose client budget separately.
    pub const fn new(grace_secs: u32, graceful_timeout: Duration) -> Self {
        Self {
            grace_secs,
            graceful_timeout,
        }
    }
}

/// How the managed stop reached a verified stopped state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum StopOutcome {
    /// Compose completed the stop, or the stack was already stopped.
    Graceful,
    /// A native stop with zero grace was issued for surviving container IDs.
    Fallback,
}

impl Compose {
    /// Stop the managed project, keeping its containers and volumes.
    ///
    /// Verify the caller's ownership labels before the stop and re-read the
    /// runtime afterwards. Only IDs observed before the stop are eligible for
    /// fallback. The caller serializes project operations with other writers.
    pub fn stop_managed(
        &self,
        options: &ManagedStop,
        timeout: Duration,
    ) -> Result<StopOutcome, Error> {
        const OP: &str = "stop managed Compose project";
        let budget = Budget::new(timeout, OP)?;
        if options.graceful_timeout.is_zero() {
            return Err(Error::InvalidSpec(
                "managed Compose stop needs a positive graceful timeout",
            ));
        }
        let original = self.active_project_ids(budget)?;
        if original.is_empty() {
            return Ok(StopOutcome::Graceful);
        }
        let args = [
            "stop".into(),
            format!("--timeout={}", options.grace_secs).into(),
        ];
        let graceful = self
            .compose(
                &args,
                &self.spec.env,
                budget.capped(options.graceful_timeout)?,
                OP,
            )?
            .status();
        if matches!(
            graceful,
            Err(Error::Io { .. } | Error::InvalidSpec(_) | Error::InvalidOutput(_))
        ) {
            graceful?;
        }

        // nerdctl 2.3.1 logs errors from individual stops and can still
        // return zero. Inspect actual state even after a successful exit.
        let survivors = self.active_project_ids(budget)?;
        if survivors.is_empty() {
            return Ok(StopOutcome::Graceful);
        }
        if !survivors.is_subset(&original) {
            return Err(Error::InvalidOutput(
                "Compose containers changed during managed stop",
            ));
        }
        let mut args = vec!["stop", "--time", "0"];
        args.extend(survivors.iter().map(String::as_str));
        // Stop with zero grace instead of kill: engines can restart a killed
        // container with an unless-stopped policy.
        let status = self.runtime(&args, budget, OP)?.status()?;
        if self.active_project_ids(budget)?.is_empty() {
            return Ok(StopOutcome::Fallback);
        }
        require_success(OP, status)?;
        Err(Error::InvalidOutput(
            "managed Compose containers are still active",
        ))
    }

    /// Stop a process group inside an explicitly owned container. The caller
    /// supplies the full container ID and the group it started there.
    ///
    /// The guest checks for live members, sends TERM, then KILL if the group
    /// survives. The deadline bounds the local control process.
    pub fn stop_exec_group(&self, id: &str, pgid: u32, timeout: Duration) -> Result<(), Error> {
        const OP: &str = "stop managed Compose exec group";
        let id = checked_id(id)?;
        if !(2..=i32::MAX as u32).contains(&pgid) {
            return Err(Error::InvalidSpec("invalid managed exec process group"));
        }
        let budget = Budget::new(timeout, OP)?;
        let active = match self.inspect_one_allow_empty(&id, budget) {
            Ok(Some(container)) => {
                self.require_owned(&container.labels)?;
                is_active(&container)
            }
            Ok(None) => {
                if self.ps_status_for_id(&id, false, budget)?.is_none() {
                    return Ok(());
                }
                let Some(status) = self.ps_status_for_id(&id, true, budget)? else {
                    return Err(Error::InvalidSpec(
                        "Compose resource ownership labels do not match",
                    ));
                };
                is_active_status(&status)
            }
            Err(Error::Failed { .. }) if !self.project_ids(budget)?.contains(&id) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !active {
            return Ok(());
        }
        let pgid = pgid.to_string();
        let status = self
            .runtime(
                &[
                    "exec",
                    "--user",
                    "0",
                    &id,
                    "sh",
                    "-c",
                    STOP_GROUP,
                    "barge-stop",
                    &pgid,
                    "/proc",
                ],
                budget,
                OP,
            )?
            .status()?;
        if status.success() || !self.project_ids(budget)?.contains(&id) {
            return Ok(());
        }
        require_success(OP, status)
    }

    /// Stop and remove a retained container by full ID, leaving its volumes.
    /// Returns success when the ID is already absent from the project.
    pub fn remove_retained_container(
        &self,
        id: &str,
        grace_secs: u32,
        timeout: Duration,
    ) -> Result<(), Error> {
        let id = checked_id(id)?;
        let budget = Budget::new(timeout, "remove retained Compose container")?;
        let Some(container) = self.current_container(&id, budget)? else {
            return Ok(());
        };
        self.require_owned(&container.labels)?;
        self.remove_owned_container(&container, grace_secs, budget)
    }

    /// List retained named volumes owned by this Compose project, independently
    /// of whether any containers are currently present.
    pub fn list_retained_volumes(&self, timeout: Duration) -> Result<Vec<String>, Error> {
        const OP: &str = "list retained Compose volumes";
        let budget = Budget::new(timeout, OP)?;
        let output = checked_output(self.runtime(&["volume", "ls", "--quiet"], budget, OP)?, OP)?;
        let names = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid Compose volume listing"))?;
        let mut owned = BTreeSet::new();
        for listed in names.lines().map(str::trim).filter(|line| !line.is_empty()) {
            validate_name(listed)
                .map_err(|_| Error::InvalidOutput("invalid Compose volume name in listing"))?;
            let inspect = self
                .runtime(&["volume", "inspect", listed], budget, OP)?
                .output()?;
            if !inspect.status.success() {
                continue;
            }
            let Ok(rows) = serde_json::from_slice::<Vec<Volume>>(&inspect.stdout) else {
                continue;
            };
            let [row] = rows.as_slice() else {
                continue;
            };
            if row.name != listed {
                continue;
            }
            let Some(labels) = row.labels.as_ref() else {
                continue;
            };
            if self.require_owned(labels).is_err() {
                continue;
            }
            if self.is_nerdctl()
                && self
                    .spec
                    .ownership_labels
                    .keys()
                    .all(|key| key == COMPOSE_PROJECT_LABEL)
                && labels
                    .get("com.docker.compose.volume")
                    .is_none_or(String::is_empty)
                && !listed
                    .strip_prefix(&self.spec.project)
                    .and_then(|rest| rest.strip_prefix(['-', '_']))
                    .is_some_and(|suffix| !suffix.is_empty())
            {
                continue;
            }
            owned.insert(listed.to_owned());
        }
        Ok(owned.into_iter().collect())
    }

    /// Remove an explicitly named retained volume after inspecting its project
    /// and caller labels. The engine may refuse a volume that is in use.
    /// Serialize volume creation and removal with other project writers.
    pub fn remove_retained_volume(&self, name: &str, timeout: Duration) -> Result<(), Error> {
        const OP: &str = "remove retained Compose volume";
        validate_name(name)?;
        let budget = Budget::new(timeout, OP)?;
        let output = self
            .runtime(&["volume", "inspect", name], budget, OP)?
            .output()?;
        if !output.status.success() {
            if !self.volume_is_present(name, budget)? {
                return Ok(());
            }
            return require_success("inspect retained Compose volume", output.status);
        }
        let rows: Vec<Volume> = serde_json::from_slice(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid Compose volume inspect output"))?;
        let [row] = rows.as_slice() else {
            return Err(Error::InvalidOutput(
                "Compose volume inspect did not return one volume",
            ));
        };
        if row.name != name {
            return Err(Error::InvalidOutput(
                "Compose volume inspect returned a different name",
            ));
        }
        let labels = row.labels.as_ref().ok_or(Error::InvalidSpec(
            "Compose volume ownership labels are missing",
        ))?;
        self.require_owned(labels)?;
        // nerdctl 2.3.1 only copies standard labels onto its named volumes.
        // When using project-only ownership, also require its generated name
        // form or the recorded Compose volume key for explicitly named volumes.
        if self.is_nerdctl()
            && self
                .spec
                .ownership_labels
                .keys()
                .all(|key| key == COMPOSE_PROJECT_LABEL)
            && labels
                .get("com.docker.compose.volume")
                .is_none_or(String::is_empty)
            && !name
                .strip_prefix(&self.spec.project)
                .and_then(|rest| rest.strip_prefix(['-', '_']))
                .is_some_and(|suffix| !suffix.is_empty())
        {
            return Err(Error::InvalidSpec(
                "nerdctl volume has no Compose volume key or project-qualified name",
            ));
        }
        let status = self
            .runtime(&["volume", "rm", name], budget, OP)?
            .status()?;
        if !status.success() && !self.volume_is_present(name, budget)? {
            return Ok(());
        }
        require_success(OP, status)
    }

    pub(super) fn clear_name_conflict(
        &self,
        conflict: &NameConflict,
        budget: Budget<'_>,
    ) -> Result<bool, Error> {
        const STALE_CONTAINER_GRACE_SECS: u32 = 10;
        let Some(container) = self.current_container(&conflict.id, budget)? else {
            return Ok(false);
        };
        // The diagnostic only nominates a candidate. Inspect that exact ID
        // for the claimed name and caller's ownership before any mutation.
        if container.name != conflict.name || self.require_owned(&container.labels).is_err() {
            return Ok(false);
        }
        self.remove_owned_container(&container, STALE_CONTAINER_GRACE_SECS, budget)?;
        Ok(true)
    }

    fn require_owned(&self, labels: &BTreeMap<String, String>) -> Result<(), Error> {
        if labels.get(COMPOSE_PROJECT_LABEL) != Some(&self.spec.project)
            || self
                .spec
                .ownership_labels
                .iter()
                .any(|(key, value)| labels.get(key) != Some(value))
        {
            return Err(Error::InvalidSpec(
                "Compose resource ownership labels do not match",
            ));
        }
        Ok(())
    }

    fn active_project_ids(&self, budget: Budget<'_>) -> Result<BTreeSet<String>, Error> {
        let ids = self.project_ids(budget)?;
        let containers = self.inspect_ids(&ids.iter().map(String::as_str).collect(), budget)?;
        for container in &containers {
            self.require_owned(&container.labels)?;
        }
        Ok(containers
            .into_iter()
            .filter(is_active)
            .map(|container| container.id)
            .collect())
    }

    pub(super) fn current_container(
        &self,
        id: &str,
        budget: Budget<'_>,
    ) -> Result<Option<InspectedContainer>, Error> {
        match self.inspect_ids(&BTreeSet::from([id]), budget) {
            Ok(mut rows) => Ok(rows.pop()),
            Err(Error::Failed { .. }) if !self.project_ids(budget)?.contains(id) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn ps_status_for_id(
        &self,
        id: &str,
        require_ownership: bool,
        budget: Budget<'_>,
    ) -> Result<Option<String>, Error> {
        const OP: &str = "verify Compose container ownership with ps";
        let mut filters = Vec::new();
        if require_ownership {
            filters.push(format!(
                "label={COMPOSE_PROJECT_LABEL}={}",
                self.spec.project
            ));
            filters.extend(
                self.spec
                    .ownership_labels
                    .iter()
                    .map(|(key, value)| format!("label={key}={value}")),
            );
        }
        let mut args = vec!["ps", "--all", "--no-trunc"];
        for filter in &filters {
            args.extend(["--filter", filter]);
        }
        args.extend(["--format", "{{.ID}}\t{{.Status}}"]);
        let output = checked_output(self.runtime(&args, budget, OP)?, OP)?;
        let stdout = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid Compose container ps output"))?;
        let mut found = None;
        for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
            let (listed_id, status) = line
                .split_once('\t')
                .ok_or(Error::InvalidOutput("invalid Compose container ps row"))?;
            let listed_id = parse_full_container_id(listed_id).ok_or(Error::InvalidOutput(
                "Compose ps returned a partial container ID",
            ))?;
            if listed_id == id {
                if status.is_empty() || found.is_some() {
                    return Err(Error::InvalidOutput("invalid Compose container ps row"));
                }
                found = Some(status.to_owned());
            }
        }
        Ok(found)
    }

    pub(super) fn remove_owned_container(
        &self,
        container: &InspectedContainer,
        grace_secs: u32,
        budget: Budget<'_>,
    ) -> Result<(), Error> {
        let id = container.id.as_str();
        if is_active(container) {
            const OP: &str = "stop retained Compose container";
            let grace = grace_secs.to_string();
            let status = self
                .runtime(&["stop", "--time", &grace, id], budget, OP)?
                .status_until(budget.stop_requested)?;
            if !status.success() {
                let Some(current) = self.current_container(id, budget)? else {
                    return Ok(());
                };
                if is_active(&current) {
                    require_success(OP, status)?;
                }
            }
        }
        const OP: &str = "remove retained Compose container";
        // Native stop records the operator stop for restart policies. Plain rm
        // also refuses if a concurrent writer started the ID again.
        let status = self
            .runtime(&["rm", id], budget, OP)?
            .status_until(budget.stop_requested)?;
        if !status.success() && !self.project_ids(budget)?.contains(id) {
            return Ok(());
        }
        require_success(OP, status)
    }

    fn volume_is_present(&self, name: &str, budget: Budget<'_>) -> Result<bool, Error> {
        const OP: &str = "list retained Compose volumes";
        let output = checked_output(self.runtime(&["volume", "ls", "--quiet"], budget, OP)?, OP)?;
        let names = std::str::from_utf8(&output.stdout)
            .map_err(|_| Error::InvalidOutput("invalid Compose volume listing"))?;
        let mut present = false;
        for listed in names.lines().map(str::trim).filter(|line| !line.is_empty()) {
            validate_name(listed)
                .map_err(|_| Error::InvalidOutput("invalid Compose volume name in listing"))?;
            present |= listed == name;
        }
        Ok(present)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Volume {
    name: String,
    labels: Option<BTreeMap<String, String>>,
}

fn checked_id(id: &str) -> Result<String, Error> {
    parse_full_container_id(id).ok_or(Error::InvalidSpec(
        "managed Compose operations need a full container ID",
    ))
}

pub(super) fn is_active(container: &InspectedContainer) -> bool {
    if container.status.is_empty() {
        // The inspect parser admitted the exact nerdctl never-started shape.
        return false;
    }
    container.running
        || !matches!(
            ContainerStatus::from(container.status.as_str()).lifecycle,
            ContainerLifecycle::Created | ContainerLifecycle::Exited,
        )
}

fn is_active_status(status: &str) -> bool {
    if status.is_empty() {
        // The inspect parser admitted the exact nerdctl never-started shape.
        return false;
    }
    !matches!(
        ContainerStatus::from(status).lifecycle,
        ContainerLifecycle::Created | ContainerLifecycle::Exited,
    )
}

// kill -0 reports zombies as alive. Observe the group before each signal
// and wait for non-zombie members to disappear. Try both group-signal
// spellings since some shells reject -- for the kill builtin.
const STOP_GROUP: &str = r#"
pgid=$1
proc_root=$2
observe() {
  if [ -r "$proc_root/self/stat" ]; then
    for d in "$proc_root"/[0-9]*; do
      stat=$(cat "$d/stat" 2>/dev/null) || continue
      set -f
      set -- ${stat##*)}
      set +f
      [ "$3" = "$pgid" ] || continue
      case "$1" in Z|X) : ;; *) return 0 ;; esac
    done
    return 1
  fi
  rows=$(ps -Ao pgid=,stat=) || return 2
  [ -n "$rows" ] || return 2
  set -f
  set -- $rows
  set +f
  while [ "$#" -ge 2 ]; do
    group=$1 state=$2
    shift 2
    [ "$group" = "$pgid" ] || continue
    case "$state" in Z*|X*) : ;; *) return 0 ;; esac
  done
  return 1
}
check() {
  observe
  case $? in 0) return 0 ;; 1) exit 0 ;; *) exit 1 ;; esac
}
for sig in TERM KILL; do
  check
  kill "-$sig" -- "-$pgid" 2>/dev/null || kill "-$sig" "-$pgid" 2>/dev/null || :
  i=0
  while [ "$i" -lt 12 ]; do
    sleep 0.25
    check
    i=$((i+1))
  done
done
exit 1
"#;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;
    use std::process::{Command, ExitStatus};

    use tempfile::TempDir;

    use super::*;
    use crate::Invocation;

    const PROC_FIXTURE: &str = r#"
signal_log=$3
kill() {
  printf '%s\n' "$*" >> "$signal_log"
  if [ "$1" = -KILL ]; then
    rm "$proc_root/3214/stat"
  fi
}
sleep() { :; }
ps() { return 2; }
"#;

    fn proc_fixture(member_state: &str) -> io::Result<TempDir> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("self"))?;
        fs::write(root.path().join("self/stat"), "")?;
        fs::create_dir(root.path().join("3214"))?;
        fs::write(
            root.path().join("3214/stat"),
            format!("3214 (worker (guest)) {member_state} 1 321 321 0\n"),
        )?;
        fs::create_dir(root.path().join("4321"))?;
        fs::write(
            root.path().join("4321/stat"),
            "4321 (foreign) S 1 4321 4321 0\n",
        )?;
        Ok(root)
    }

    fn stop_fixture(root: &TempDir) -> Result<ExitStatus, Error> {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                &format!("{PROC_FIXTURE}{STOP_GROUP}"),
                "barge-stop",
                "321",
            ])
            .arg(root.path())
            .arg(root.path().join("signals"));
        Invocation::new(
            command,
            "test Compose exec group stop",
            Duration::from_secs(5),
        )
        .status()
    }

    #[test]
    fn procfs_stop_escalates_while_the_owned_member_remains_live() {
        let root = proc_fixture("S").unwrap();
        assert!(stop_fixture(&root).unwrap().success());
        assert_eq!(
            fs::read_to_string(root.path().join("signals")).unwrap(),
            "-TERM -- -321\n-KILL -- -321\n"
        );
        assert!(root.path().join("4321/stat").exists());
    }

    #[test]
    fn procfs_stop_does_not_signal_a_group_without_live_members() {
        let root = proc_fixture("Z").unwrap();
        assert!(stop_fixture(&root).unwrap().success());
        assert!(!root.path().join("signals").exists());
    }
}
