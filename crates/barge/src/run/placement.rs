//! Live-state filtering, ranking and explanation for platform run placement.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::machine_state::{MachineState, Unavailable};
use super::targets::{RemoteTarget, WhenUserActive};
use super::{DenyReason, RunRequest};
use crate::os::{HostLoad, MemoryPressure};

/// Evidence source for a daemon's user-activity observation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserActivitySource {
    /// GNOME Mutter reported real input idle time.
    IdleMonitor,
    /// The idle counter was reset by a machine resume, rather than by input.
    ResumeGrace,
    /// logind established the session state without an idle-time measurement.
    Logind,
    /// A desktop session helper's presence file supplied the state.
    PresenceFile,
    /// The daemon could not determine user activity.
    #[serde(other)]
    #[default]
    Unknown,
}

impl fmt::Display for UserActivitySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::IdleMonitor => "idle_monitor",
            Self::ResumeGrace => "resume_grace",
            Self::Logind => "logind",
            Self::PresenceFile => "presence_file",
            Self::Unknown => "unknown",
        })
    }
}

/// Linux PSI `some avg10` memory pressure threshold (10%, as a fraction).
pub(super) const REMOTE_PRESSURE_THRESHOLD: f64 = 0.10;

/// Live resource metrics observed on a remote machine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoteLoad {
    /// Available memory in bytes.
    pub mem_available_bytes: Option<u64>,
    /// Total physical memory in bytes.
    pub mem_total_bytes: Option<u64>,
    /// Linux PSI `some avg10` memory pressure as a fraction (`0.0..=1.0`).
    pub mem_pressure: Option<f64>,
    /// macOS memory pressure level, when reported by a macOS remote.
    pub pressure_level: Option<MemoryPressure>,
    /// 1-minute load average divided by online CPU cores.
    pub load_per_core: Option<f64>,
    /// True when a seated graphical session is active, unlocked and not idle.
    pub user_active: Option<bool>,
    /// Source used to classify `user_active`.
    pub user_active_source: UserActivitySource,
    /// Verbatim presence-file `source` when the load came via a presence file.
    pub presence_source: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{
        check_remote_filter, RemoteFilter, RemoteLiveState, RemoteLoad, UserActivitySource,
    };
    use crate::run::targets::RemoteTarget;

    #[test]
    fn unknown_user_activity_source_still_skips_an_active_target() {
        let target: RemoteTarget = serde_json::from_value(serde_json::json!({
            "machine": "pc",
            "max": 1,
            "platform": "linux-x86_64",
            "when_user_active": "skip"
        }))
        .unwrap();
        let live = RemoteLiveState::Awake {
            load: Some(RemoteLoad {
                user_active: Some(true),
                user_active_source: UserActivitySource::Unknown,
                ..RemoteLoad::default()
            }),
            labels: Vec::new(),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        };

        assert_eq!(
            check_remote_filter(&target, &live),
            Some(RemoteFilter::UserActive {
                source: UserActivitySource::Unknown,
                presence: None,
            })
        );
    }

    #[test]
    fn presence_source_is_shown_in_the_skip_reason() {
        let target: RemoteTarget = serde_json::from_value(serde_json::json!({
            "machine": "pc",
            "max": 1,
            "platform": "linux-x86_64",
            "when_user_active": "skip"
        }))
        .unwrap();
        let live = RemoteLiveState::Awake {
            load: Some(RemoteLoad {
                user_active: Some(true),
                user_active_source: UserActivitySource::IdleMonitor,
                presence_source: Some("inhibitor".to_string()),
                ..RemoteLoad::default()
            }),
            labels: Vec::new(),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        };

        assert_eq!(
            check_remote_filter(&target, &live),
            Some(RemoteFilter::UserActive {
                source: UserActivitySource::IdleMonitor,
                presence: Some("inhibitor".to_string()),
            })
        );
        assert_eq!(
            check_remote_filter(&target, &live).map(|filter| filter.to_string()),
            Some("user active, source: idle_monitor (presence: inhibitor)".to_string())
        );
    }
}

/// Live state of a remote machine as observed by a [`RemoteStateProbe`].
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteLiveState {
    /// The daemon answered and is awake; `load` is `None` for older daemons
    /// that omit the `load` block.
    Awake {
        load: Option<RemoteLoad>,
        labels: Vec<String>,
        run_capabilities: Vec<String>,
        run_images: Vec<String>,
        /// Reason the daemon refuses native (non-container) runs, when known.
        /// Omitted (`None`) when native runs are ready, when the daemon has a
        /// default container image, or on older daemons.
        native_refusal: Option<String>,
    },
    /// The machine is asleep or unreachable (no live state; passes filters and
    /// will be woken on execution).
    Asleep,
    /// Live state was not probed or could not be interpreted. Places by slots
    /// without assuming asleep.
    Unknown,
}

/// Probes live state of remote targets during run placement.
pub trait RemoteStateProbe {
    /// Observe the live state of `machine` (its identifier in `run-targets.json`).
    fn probe(&self, machine: &str) -> RemoteLiveState;
}

/// Default probe that reports no live state, placing by slots alone.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoRemoteStateProbe;

impl RemoteStateProbe for NoRemoteStateProbe {
    fn probe(&self, _machine: &str) -> RemoteLiveState {
        RemoteLiveState::Unknown
    }
}

impl RemoteLiveState {
    fn labels(&self) -> &[String] {
        match self {
            Self::Awake { labels, .. } => labels,
            Self::Asleep | Self::Unknown => &[],
        }
    }

    fn has_capability(&self, name: &str) -> bool {
        match self {
            Self::Awake {
                run_capabilities, ..
            } => run_capabilities.iter().any(|cap| cap == name),
            Self::Asleep | Self::Unknown => true,
        }
    }

    fn supports_cwd(&self) -> bool {
        self.has_capability("cwd")
    }

    fn supports_submodules(&self) -> bool {
        self.has_capability("submodules")
    }

    fn image_skip_reason(&self, image: &str) -> Option<String> {
        let Self::Awake { run_images, .. } = self else {
            return None;
        };
        if !self.has_capability("images") {
            Some(format!(
                "daemon does not support named run images (required profile {image:?})"
            ))
        } else if !run_images.iter().any(|name| name == image) {
            Some(format!(
                "daemon does not advertise run image profile {image:?}"
            ))
        } else {
            None
        }
    }

    fn native_refusal(&self) -> Option<&str> {
        match self {
            Self::Awake { native_refusal, .. } => native_refusal.as_deref(),
            Self::Asleep | Self::Unknown => None,
        }
    }
}

/// Status of one candidate considered during placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    /// Chosen to run the request.
    Selected,
    /// Passed filters and had capacity, but was outranked.
    Eligible,
    /// Dropped by a hard live-state filter (low RAM, pressure or user active).
    Skipped,
    /// No free slot (or display slot busy).
    Full,
    /// Blocked by an operator hold.
    Held,
    /// Platform, capability or host policy prevented use.
    Unavailable,
}

/// Per-candidate explanation recorded in JSON and used to build `why`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateNote {
    /// Target identifier: a remote machine name, `"host"`, or a container profile.
    pub target: String,
    /// Outcome for this candidate.
    pub status: CandidateStatus,
    /// Concise human-readable summary of the candidate's state or skip reason.
    pub note: String,
}

/// Hard-filter reason that dropped a remote candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RemoteFilter {
    LowMemory {
        available_bytes: u64,
        floor_bytes: u64,
    },
    MemoryPressure {
        detail: String,
    },
    UserActive {
        source: UserActivitySource,
        presence: Option<String>,
    },
}

impl fmt::Display for RemoteFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LowMemory {
                available_bytes,
                floor_bytes,
            } => write!(
                f,
                "low memory: {} < {} floor",
                format_gib(*available_bytes),
                format_gib(*floor_bytes)
            ),
            Self::MemoryPressure { detail } => write!(f, "memory pressure: {detail}"),
            Self::UserActive { source, presence } => {
                if let Some(presence) = presence {
                    write!(f, "user active, source: {source} (presence: {presence})")
                } else {
                    write!(f, "user active, source: {source}")
                }
            }
        }
    }
}

/// Outcome of evaluating all matching remote targets against slots and live state.
pub(super) struct RemoteEvaluation<'a> {
    pub(super) selected: Option<SelectedRemote<'a>>,
    pub(super) unavailable: Unavailable,
    pub(super) candidates: Vec<CandidateNote>,
}

pub(super) struct SelectedRemote<'a> {
    pub(super) target: &'a RemoteTarget,
    pub(super) slot: u32,
    pub(super) free_slots: u32,
    pub(super) live: RemoteLiveState,
}

struct EligibleRemote<'a> {
    target: &'a RemoteTarget,
    index: usize,
    slot: u32,
    free_slots: u32,
    warm: bool,
    live: RemoteLiveState,
    has_live_load: bool,
    headroom_bytes: Option<u64>,
    load_per_core: Option<f64>,
}

/// Identify targets to probe outside the account lock. Requirements that can
/// rule out a daemon are checked before counting its slots or holds.
pub(super) fn machines_to_probe<'a>(
    records: &MachineState,
    targets: impl Iterator<Item = &'a RemoteTarget>,
    request: &RunRequest,
) -> Vec<String> {
    if !request.needs.labels.is_empty() || request.submodules.is_some() || request.image.is_some() {
        return targets.map(|target| target.machine.clone()).collect();
    }
    let mut machines = Vec::new();
    for target in targets {
        let machine = target.machine.as_str();
        let record = records.machines.get(machine);
        if record.is_some_and(|record| record.hold.is_some()) {
            continue;
        }
        let active = record.map_or(0, |record| {
            record
                .slots
                .values()
                .filter(|slot| slot.lease.is_some())
                .count()
        });
        if active < target.max as usize {
            machines.push(machine.to_owned());
        }
    }
    machines
}

/// Sample live state for the given machines without holding any account lock.
pub(super) fn sample_remotes(
    machines: &[String],
    probe: &dyn RemoteStateProbe,
) -> BTreeMap<String, RemoteLiveState> {
    let mut states = BTreeMap::new();
    for machine in machines {
        states.insert(machine.clone(), probe.probe(machine));
    }
    states
}

/// Evaluate matching remote targets: apply slot, hold and hard live-state
/// filters using pre-sampled `live_states`, rank eligible remotes, and record
/// per-candidate notes. Performs no network I/O.
pub(super) fn evaluate_remotes<'a>(
    records: &MachineState,
    targets: impl Iterator<Item = &'a RemoteTarget>,
    request: &RunRequest,
    has_cwd: bool,
    live_states: &BTreeMap<String, RemoteLiveState>,
) -> RemoteEvaluation<'a> {
    let mut eligible: Vec<EligibleRemote<'a>> = Vec::new();
    let mut candidates: Vec<CandidateNote> = Vec::new();
    let mut first_full: Option<String> = None;
    let mut filtered_details: Vec<String> = Vec::new();
    let mut held = false;
    let display = request.needs.display;
    let submodules = request.submodules.is_some();

    for (index, target) in targets.enumerate() {
        let machine = target.machine.as_str();
        let observed = live_states
            .get(machine)
            .unwrap_or(&RemoteLiveState::Unknown);
        if submodules && !observed.supports_submodules() {
            let reason = "submodules need a newer barged";
            filtered_details.push(format!("{machine}: {reason}"));
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Skipped,
                note: reason.to_owned(),
            });
            continue;
        }
        if let Some(reason) = request
            .image
            .as_deref()
            .and_then(|image| observed.image_skip_reason(image))
        {
            filtered_details.push(format!("{machine}: {reason}"));
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Skipped,
                note: reason,
            });
            continue;
        }
        if request.image.is_none() {
            if let Some(reason) = observed.native_refusal() {
                filtered_details.push(format!("{machine}: native runs refused ({reason})"));
                candidates.push(CandidateNote {
                    target: machine.to_owned(),
                    status: CandidateStatus::Skipped,
                    note: format!("native runs refused: {reason}"),
                });
                continue;
            }
        }
        let missing: Vec<_> = request
            .needs
            .labels
            .iter()
            .filter(|label| !observed.labels().contains(label))
            .collect();
        if !missing.is_empty() {
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Skipped,
                note: format!("required labels not confirmed: {missing:?}"),
            });
            continue;
        }
        let record = records.machines.get(machine);

        if display
            && record.is_some_and(|record| {
                record
                    .slots
                    .values()
                    .any(|slot| slot.lease.as_ref().is_some_and(|lease| lease.display))
            })
        {
            first_full.get_or_insert_with(|| machine.to_owned());
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Full,
                note: "display slot busy".to_owned(),
            });
            continue;
        }

        if let Some(hold) = record.and_then(|record| record.hold.as_ref()) {
            held = true;
            let note = match hold.reason.as_deref() {
                Some(reason) => format!("held ({reason})"),
                None => "held".to_owned(),
            };
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Held,
                note,
            });
            continue;
        }

        let active = record.map_or(0, |record| {
            record
                .slots
                .values()
                .filter(|slot| slot.lease.is_some())
                .count()
        });
        if active >= target.max as usize {
            first_full.get_or_insert_with(|| machine.to_owned());
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Full,
                note: format!("0 of {} free", target.max),
            });
            continue;
        }

        let free_slots = target.max.saturating_sub(active as u32);

        if has_cwd && !observed.supports_cwd() {
            let reason = "cwd needs a newer barged".to_owned();
            filtered_details.push(format!("{machine}: {reason}"));
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Skipped,
                note: reason,
            });
            continue;
        }
        if submodules && !observed.supports_submodules() {
            let reason = "submodules need a newer barged".to_owned();
            filtered_details.push(format!("{machine}: {reason}"));
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Skipped,
                note: reason,
            });
            continue;
        }

        let live = observed.clone();

        if let Some(filter) = check_remote_filter(target, &live) {
            let reason = filter.to_string();
            filtered_details.push(format!("{machine}: {reason}"));
            candidates.push(CandidateNote {
                target: machine.to_owned(),
                status: CandidateStatus::Skipped,
                note: reason,
            });
            continue;
        }

        let warm_slot = record.and_then(|record| {
            record
                .slots
                .range(..target.max)
                .find(|(_, slot)| slot.lease.is_none() && slot.repo == request.source.repo)
                .map(|(&slot, _)| slot)
        });
        let (slot, warm) = match warm_slot {
            Some(slot) => (slot, true),
            None => {
                let Some(slot) = (0..target.max).find(|slot| {
                    record
                        .and_then(|record| record.slots.get(slot))
                        .is_none_or(|slot| slot.lease.is_none())
                }) else {
                    first_full.get_or_insert_with(|| machine.to_owned());
                    candidates.push(CandidateNote {
                        target: machine.to_owned(),
                        status: CandidateStatus::Full,
                        note: format!("0 of {} free", target.max),
                    });
                    continue;
                };
                (slot, false)
            }
        };

        let has_live_load = matches!(live, RemoteLiveState::Awake { load: Some(_), .. });
        let (headroom_bytes, load_per_core) = live_metrics(target, &live);
        eligible.push(EligibleRemote {
            target,
            index,
            slot,
            free_slots,
            warm,
            live,
            has_live_load,
            headroom_bytes,
            load_per_core,
        });
    }

    if eligible.is_empty() {
        let unavailable = if !filtered_details.is_empty() && first_full.is_none() {
            Unavailable::Filtered {
                detail: filtered_details.join("; "),
            }
        } else if let Some(machine) = first_full {
            Unavailable::Full { machine }
        } else if held {
            Unavailable::Held
        } else {
            Unavailable::NoMatch
        };
        return RemoteEvaluation {
            selected: None,
            unavailable,
            candidates,
        };
    }

    // Preserve exact slot + declaration-order ranking for display runs and when
    // no eligible remote supplies a live `load` block (older daemons / no probe).
    let any_live_load = !display && eligible.iter().any(|entry| entry.has_live_load);
    eligible.sort_by(|a, b| compare_eligible(a, b, display, any_live_load));

    let mut iter = eligible.into_iter();
    let best = iter.next();
    let mut selected = None;
    if let Some(best) = best {
        candidates.push(CandidateNote {
            target: best.target.machine.clone(),
            status: CandidateStatus::Selected,
            note: remote_summary(best.free_slots, best.target.max, &best.live),
        });
        selected = Some(SelectedRemote {
            target: best.target,
            slot: best.slot,
            free_slots: best.free_slots,
            live: best.live,
        });
    }
    for other in iter {
        candidates.push(CandidateNote {
            target: other.target.machine.clone(),
            status: CandidateStatus::Eligible,
            note: remote_summary(other.free_slots, other.target.max, &other.live),
        });
    }

    RemoteEvaluation {
        selected,
        unavailable: Unavailable::NoMatch,
        candidates,
    }
}

fn check_remote_filter(target: &RemoteTarget, live: &RemoteLiveState) -> Option<RemoteFilter> {
    let RemoteLiveState::Awake {
        load: Some(load), ..
    } = live
    else {
        return None;
    };
    if let (Some(floor), Some(avail)) = (
        target.effective_min_available_bytes(),
        load.mem_available_bytes,
    ) {
        if avail < floor {
            return Some(RemoteFilter::LowMemory {
                available_bytes: avail,
                floor_bytes: floor,
            });
        }
    }
    if let Some(psi) = load.mem_pressure {
        if psi.is_finite() && psi >= REMOTE_PRESSURE_THRESHOLD {
            let pct = (psi * 100.0).round() as u64;
            return Some(RemoteFilter::MemoryPressure {
                detail: format!("{pct}%"),
            });
        }
    }
    if let Some(level @ (MemoryPressure::Warn | MemoryPressure::Critical)) = load.pressure_level {
        return Some(RemoteFilter::MemoryPressure {
            detail: level.as_str().to_owned(),
        });
    }
    if target.when_user_active == WhenUserActive::Skip && load.user_active == Some(true) {
        return Some(RemoteFilter::UserActive {
            source: load.user_active_source,
            presence: load.presence_source.clone(),
        });
    }
    None
}

fn live_metrics(target: &RemoteTarget, live: &RemoteLiveState) -> (Option<u64>, Option<f64>) {
    let RemoteLiveState::Awake {
        load: Some(load), ..
    } = live
    else {
        return (None, None);
    };
    let floor = target.effective_min_available_bytes().unwrap_or(0);
    let headroom = load
        .mem_available_bytes
        .map(|avail| avail.saturating_sub(floor));
    let lpc = load
        .load_per_core
        .filter(|value| value.is_finite() && *value >= 0.0);
    (headroom, lpc)
}

fn awake_rank(live: &RemoteLiveState) -> u8 {
    match live {
        RemoteLiveState::Awake { .. } => 2,
        RemoteLiveState::Unknown => 1,
        RemoteLiveState::Asleep => 0,
    }
}

/// Compare two eligible remotes so the better candidate sorts earlier (`Less`).
fn compare_eligible(
    a: &EligibleRemote<'_>,
    b: &EligibleRemote<'_>,
    display: bool,
    any_live_load: bool,
) -> Ordering {
    if display || !any_live_load {
        // Display runs and daemons without a `load` block preserve the original
        // slot-only ordering: warm slot, then declaration order, then slot.
        return b
            .warm
            .cmp(&a.warm)
            .then_with(|| a.index.cmp(&b.index))
            .then_with(|| a.slot.cmp(&b.slot));
    }
    // 1. Awake beats asleep.
    awake_rank(&b.live)
        .cmp(&awake_rank(&a.live))
        // 2. Warm slot for same repo beats cold slot.
        .then_with(|| b.warm.cmp(&a.warm))
        // 3. Higher memory headroom above floor wins.
        .then_with(|| b.headroom_bytes.cmp(&a.headroom_bytes))
        // 4. Lower load per core wins (Some beats None).
        .then_with(|| match (a.load_per_core, b.load_per_core) {
            (Some(la), Some(lb)) => la.total_cmp(&lb),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        // 5. Higher static capabilities break ties when live state is active.
        .then_with(|| b.target.static_rank().cmp(&a.target.static_rank()))
        // 6. Declaration order, then slot number.
        .then_with(|| a.index.cmp(&b.index))
        .then_with(|| a.slot.cmp(&b.slot))
}

/// Format a concise summary of a selected or eligible remote candidate.
pub(super) fn remote_summary(free_slots: u32, max_slots: u32, live: &RemoteLiveState) -> String {
    let mut parts = vec![format!("{free_slots} of {max_slots} free")];
    match live {
        RemoteLiveState::Awake {
            load: Some(load), ..
        } => {
            if let Some(avail) = load.mem_available_bytes {
                parts.push(format!("{} available", format_gib(avail)));
            }
        }
        RemoteLiveState::Asleep => {
            parts.push("asleep".to_owned());
        }
        RemoteLiveState::Awake { load: None, .. } | RemoteLiveState::Unknown => {}
    }
    parts.join(", ")
}

/// Format a concise `why` string for a remote selection.
pub(super) fn explain_remote(selected: &SelectedRemote<'_>) -> String {
    format!(
        "{}: {}",
        selected.target.machine,
        remote_summary(selected.free_slots, selected.target.max, &selected.live)
    )
}

/// Format a concise note for the host candidate.
pub(super) fn host_summary(load: &HostLoad) -> String {
    let mut parts = Vec::new();
    if let Some(avail) = load.mem_available_bytes {
        parts.push(format!("{} available", format_gib(avail)));
    }
    if load.is_critical() {
        parts.push("critical memory pressure".to_owned());
    }
    if parts.is_empty() {
        "available".to_owned()
    } else {
        parts.join(", ")
    }
}

/// Format a concise `why` string for a native host placement.
pub(super) fn explain_host(candidates: &[CandidateNote], load: &HostLoad) -> String {
    let mut parts = Vec::new();
    for candidate in candidates {
        if candidate.target == "host" {
            continue;
        }
        match candidate.status {
            CandidateStatus::Skipped => {
                parts.push(format!("{} skipped ({})", candidate.target, candidate.note));
            }
            CandidateStatus::Full => {
                parts.push(format!("{} full", candidate.target));
            }
            CandidateStatus::Held => {
                parts.push(format!("{} {}", candidate.target, candidate.note));
            }
            CandidateStatus::Selected
            | CandidateStatus::Eligible
            | CandidateStatus::Unavailable => {}
        }
    }
    if let Some(avail) = load.mem_available_bytes {
        let mut host_part = format!("host {} available", format_gib(avail));
        if load.is_critical() {
            host_part.push_str(" (critical pressure, floor)");
        }
        parts.push(host_part);
    } else if load.is_critical() {
        parts.push("critical memory pressure (floor)".to_owned());
    }
    if parts.is_empty() {
        "host: available".to_owned()
    } else {
        format!("host: {}", parts.join(", "))
    }
}

/// Format a concise `why` string for a container placement.
pub(super) fn explain_container(profile: &str, candidates: &[CandidateNote]) -> String {
    let skipped: Vec<String> = candidates
        .iter()
        .filter(|c| {
            matches!(
                c.status,
                CandidateStatus::Skipped | CandidateStatus::Full | CandidateStatus::Held
            )
        })
        .map(|c| match c.status {
            CandidateStatus::Skipped => format!("{} skipped ({})", c.target, c.note),
            CandidateStatus::Full => format!("{} full", c.target),
            CandidateStatus::Held => format!("{} {}", c.target, c.note),
            _ => String::new(),
        })
        .collect();
    if skipped.is_empty() {
        format!("local container profile {profile}")
    } else {
        format!("local container profile {profile}: {}", skipped.join(", "))
    }
}

/// Format a concise `why` string for a denial.
pub(super) fn explain_denied(reason: &DenyReason, candidates: &[CandidateNote]) -> String {
    match reason {
        DenyReason::MachinesFiltered { detail } => format!("denied: {detail}"),
        DenyReason::MachinesFull => {
            let names: Vec<&str> = candidates
                .iter()
                .filter(|c| c.status == CandidateStatus::Full)
                .map(|c| c.target.as_str())
                .collect();
            if names.is_empty() {
                "denied: matching remote machines are full".to_owned()
            } else {
                format!("denied: {} full", names.join(", "))
            }
        }
        DenyReason::MachinesHeld => {
            let names: Vec<&str> = candidates
                .iter()
                .filter(|c| c.status == CandidateStatus::Held)
                .map(|c| c.target.as_str())
                .collect();
            if names.is_empty() {
                "denied: matching remote machines are held".to_owned()
            } else {
                format!("denied: {} held", names.join(", "))
            }
        }
        DenyReason::NoMatchingPlatform => "denied: no matching platform".to_owned(),
        DenyReason::UnmetCapability => "denied: unmet capability".to_owned(),
        DenyReason::FallbackForbidden => "denied: local fallback forbidden".to_owned(),
        DenyReason::ProfileFull {
            profile,
            max,
            active,
        } => format!("denied: profile {profile} is full ({active}/{max} slots)"),
        DenyReason::NoDisplayAvailable { detail } => {
            let reason = match detail {
                super::DisplayUnavailable::HostLocked => "host locked",
                super::DisplayUnavailable::HostBusy => "host busy",
                super::DisplayUnavailable::NoDisplayTarget => "no display target available",
            };
            format!("denied: no display available ({reason})")
        }
    }
}

/// Format bytes in GiB as an integer when whole, otherwise to one decimal place.
pub(super) fn format_gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1024_u64 * 1024 * 1024) as f64;
    let rounded_tenths = (gib * 10.0).round() / 10.0;
    if (rounded_tenths - rounded_tenths.round()).abs() < 1e-9 {
        format!("{} GiB", rounded_tenths.round() as u64)
    } else {
        format!("{rounded_tenths:.1} GiB")
    }
}
