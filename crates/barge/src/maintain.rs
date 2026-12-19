//! Scheduled and on-demand housekeeping: expired idle scratch, loose-scratch
//! stragglers, and leftover area trash.
//!
//! One bounded, idempotent pass over every registered volume sweeps expired idle
//! scratch roots (including on an attached RAM volume without mounting an absent
//! one), reaps leftover entries in area `.trash/` folders, and inspects loose
//! stragglers inside registered `scratch` class folders at low I/O priority.
//! Holds, pins and ownership markers are respected identically to `sweep` and
//! `evict`. When the time bound expires, the pass records a cursor in
//! `maintain.json` and resumes from there on the next run.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::area::{Area, AreaLock, BARGE_DIR, LOCKS_DIR, TRASH_DIR};
use crate::error::{Error, Result};
use crate::hold::{self, Mode};
use crate::os::{inspect_straggler, StragglerWalkOutcome, Tree};
use crate::pin::pin_state;
use crate::root::{
    creating_id, is_creating_leftover, marker_folder, proven_creating_leftover,
    proven_creating_leftover_in, read_marker, read_marker_in, write_marker, MarkerRead, RootMarker,
    ADOPTED_ROOT_SCHEMA, MARKER_NAME,
};
use crate::space::{SkippedRoot, SweptRoot};
use crate::state::{validate_relative_path, StateDir};
use crate::trash::{
    dry_run_trash, sweep_trash_bounded, BoundedSweep, WatchdogProgress, AREA_LOCK_SKIPPED_REASON,
};
use crate::volume::VolumeState;
use crate::{Barge, Class, Core, Extra};

/// Schema name of the Barge-only maintenance state file (`maintain.json`).
pub const MAINTAIN_STATE_SCHEMA: &str = "barge.maintain-state/1";

/// Schema name of the account maintenance configuration file (`maintain-config.json`).
pub const MAINTAIN_CONFIG_SCHEMA: &str = "barge.maintain-config/1";

/// Default time bound for one maintenance pass.
pub const DEFAULT_MAINTAIN_BUDGET: Duration = Duration::from_secs(300);

/// Largest maintenance budget, leaving ten minutes before the hourly schedule
/// can start another pass.
pub const MAX_MAINTAIN_BUDGET: Duration = Duration::from_secs(50 * 60);

/// Grace period after the budget during which a running pass may finish its
/// step before the watchdog ends the process.
pub const MAINTAIN_WATCHDOG_GRACE: Duration = Duration::from_secs(120);

/// Default grace period before untouched loose scratch becomes a straggler candidate (7 days).
pub const DEFAULT_STRAGGLER_GRACE_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Synthetic area identity for resumable straggler deletions in trash.
const STRAGGLER_TRASH_AREA: &str = "barge/stragglers";
const STRAGGLER_TRASH_LABEL: &str = "straggler";
const STRAGGLER_TRASH_PREFIX: &str = ".barge-straggler-";

/// Maximum filesystem entries sampled while inspecting a large straggler tree.
pub(crate) const DEFAULT_STRAGGLER_MAX_ENTRIES: usize = 1_000;

/// How `barge maintain` handles expired loose-scratch stragglers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StragglerMode {
    /// Report candidates in output and `maintain.json` without deleting them.
    #[default]
    Report,
    /// Move expired untouched stragglers to trash and delete them.
    Delete,
}

impl StragglerMode {
    /// Lowercase name for diagnostics and status output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Delete => "delete",
        }
    }
}

/// Account-level housekeeping settings for pass budgets and straggler handling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaintainConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Pass budget in seconds when `--budget` is absent; missing means five minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_s: Option<u64>,
    #[serde(default)]
    pub straggler_mode: StragglerMode,
    #[serde(default = "default_straggler_grace_seconds")]
    pub straggler_grace_s: u64,
    #[serde(default)]
    pub straggler_exclude: Vec<String>,
}

const fn default_straggler_grace_seconds() -> u64 {
    DEFAULT_STRAGGLER_GRACE_SECONDS
}

impl Default for MaintainConfig {
    fn default() -> Self {
        Self {
            schema: Some(MAINTAIN_CONFIG_SCHEMA.to_string()),
            budget_s: None,
            straggler_mode: StragglerMode::Report,
            straggler_grace_s: DEFAULT_STRAGGLER_GRACE_SECONDS,
            straggler_exclude: Vec::new(),
        }
    }
}

impl MaintainConfig {
    /// Default configuration (five-minute budget, report mode, 7-day grace, no exclusions).
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn normalize_and_validate(&mut self) -> Result<()> {
        if let Some(budget_s) = self.budget_s {
            if budget_s == 0 || budget_s > MAX_MAINTAIN_BUDGET.as_secs() {
                return Err(Error::usage(format!(
                    "budget_s must be between 1 and {} seconds (50 minutes)",
                    MAX_MAINTAIN_BUDGET.as_secs()
                )));
            }
        }
        let mut normalized = Vec::with_capacity(self.straggler_exclude.len());
        for raw in &self.straggler_exclude {
            let trimmed = raw.trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(Error::usage("straggler_exclude entries must not be empty"));
            }
            validate_relative_path("straggler_exclude", trimmed)?;
            normalized.push(trimmed.to_string());
        }
        self.straggler_exclude = normalized;
        Ok(())
    }
}

/// What `barge maintain` did (or would do) for an expired straggler candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StragglerAction {
    /// Found in `report` mode; left untouched for operator confirmation.
    Reported,
    /// Would be deleted in `delete` mode when running with `--dry-run`.
    WouldDelete,
    /// Moved to trash and deleted in `delete` mode.
    Deleted,
    /// Inspection or deletion did not finish, so this entry remains for a later pass.
    Pending,
    /// The entry became protected after its age walk completed.
    Kept,
}

/// Method used to decide whether a loose-scratch entry was active or expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StragglerInspection {
    /// The tree fit within the entry bound and every entry was inspected.
    Full,
    /// The tree exceeded the entry bound, so a breadth-first sample was used.
    Sample,
    /// The walk stopped before it could make a complete age decision.
    Incomplete,
    /// A hold, pin, exclusion, or ownership marker prevented an age walk.
    Skipped,
}

/// Result of one straggler age check recorded in [`MaintainReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StragglerDisposition {
    Fresh,
    Expired,
    Pending,
    Protected,
}

/// One straggler age-check decision and its inspection method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StragglerDecision {
    pub path: PathBuf,
    pub inspection: StragglerInspection,
    pub disposition: StragglerDisposition,
}

/// One expired loose-scratch straggler observed by [`Barge::maintain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StragglerCandidate {
    pub path: PathBuf,
    pub bytes: u64,
    /// True when `bytes` is a lower bound from a bounded sample or partial walk.
    pub bytes_approximate: bool,
    pub age_s: u64,
    pub action: StragglerAction,
    pub inspection: StragglerInspection,
}

/// One scratch path skipped because an account exclusion rule matched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExcludedStraggler {
    pub path: PathBuf,
    pub rule: String,
}

/// Options controlling one [`Barge::maintain`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintainOptions {
    /// Preview what would be reclaimed without deleting anything or recording a run.
    pub dry_run: bool,
    /// Maximum time the pass spends before pausing for the next run to resume.
    pub budget: Duration,
    /// Grace after the budget before the watchdog ends a stuck run.
    watchdog_grace: Duration,
    /// Whether the watchdog ends the process after recording an incomplete run.
    watchdog_exit: bool,
}

impl Default for MaintainOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            budget: DEFAULT_MAINTAIN_BUDGET,
            watchdog_grace: MAINTAIN_WATCHDOG_GRACE,
            watchdog_exit: true,
        }
    }
}

impl MaintainOptions {
    /// Default options: live run with [`DEFAULT_MAINTAIN_BUDGET`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Preview mode when `dry_run` is set.
    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Time bound for one pass.
    pub fn budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    /// Grace after the budget before the watchdog ends a stuck run. Test-only:
    /// production runs always allow [`MAINTAIN_WATCHDOG_GRACE`].
    #[cfg(any(test, feature = "testing"))]
    pub fn watchdog_grace(mut self, grace: Duration) -> Self {
        self.watchdog_grace = grace;
        self
    }

    /// Whether the watchdog ends the process after recording an incomplete run.
    /// Test-only: production runs always exit so a stuck syscall cannot hold
    /// `maintain.lock` past budget plus grace.
    #[cfg(any(test, feature = "testing"))]
    pub fn watchdog_exit(mut self, exit: bool) -> Self {
        self.watchdog_exit = exit;
        self
    }
}

/// Cooperative cancellation token for one maintenance pass.
///
/// The app uses this to stop a read-only housekeeping preview when the
/// operator leaves it. Cancellation is checked between bounded steps and inside
/// long walks; a cancelled pass returns [`crate::ErrorKind::Refused`] without finishing
/// the remaining work.
#[derive(Debug, Clone, Default)]
pub struct MaintainCancel(std::sync::Arc<AtomicBool>);

impl MaintainCancel {
    /// A fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the running pass to stop. Safe to call from another thread.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Phase within one area where a bounded pass may pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintainPhase {
    Trash,
    Scratch,
    Stragglers,
    Done,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

/// Position saved when a pass pauses at its time bound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintainCursor {
    pub volume: String,
    pub area: String,
    pub phase: MaintainPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub class_stragglers: bool,
}

/// Persisted summary of the most recent completed or failed maintenance run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintainRun {
    pub started_unix_ms: u64,
    pub finished_unix_ms: u64,
    pub reclaimed_bytes: u64,
    pub reclaimed_entries: usize,
    pub kept_entries: usize,
    pub complete: bool,
    /// Time spent measuring usage after the sweeps, when the phase ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_duration_ms: Option<u64>,
    /// True when the usage phase had no time to run.
    #[serde(default, skip_serializing_if = "is_false")]
    pub usage_skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// True when the watchdog ended the run at budget plus grace. The work
    /// itself did not fail; the next run resumes from the saved cursor.
    #[serde(default, skip_serializing_if = "is_false")]
    pub budget_exceeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub straggler_mode: Option<StragglerMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub straggler_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub straggler_bytes: Option<u64>,
    /// True when `straggler_bytes` is a lower bound from sampled or partial walks.
    #[serde(default, skip_serializing_if = "is_false")]
    pub straggler_bytes_approximate: bool,
    /// Entries counted as remaining because their age walks did not finish.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub straggler_pending_count: usize,
    /// True when the pass stopped before finishing its straggler scan (paused
    /// at the time bound, stopped by the watchdog, or failed). The counts
    /// above cover only the entries the pass actually inspected.
    #[serde(default, skip_serializing_if = "is_false")]
    pub straggler_scan_incomplete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stragglers_excluded: Option<usize>,
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: Extra,
}

/// Persisted contents of `maintain.json` (read and written only by Barge).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintainState {
    pub schema: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<MaintainRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<MaintainCursor>,
    /// Start of the run currently holding `maintain.lock`, if any. Set when a
    /// live run starts and cleared when it records its result, so `status`
    /// can show a stuck run while it is still holding the lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_since_unix_ms: Option<u64>,
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: Extra,
}

/// Result returned by [`Barge::maintain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MaintainReport {
    pub dry_run: bool,
    pub started_unix_ms: u64,
    pub finished_unix_ms: u64,
    pub reclaimed_bytes: u64,
    pub reclaimed_entries: usize,
    pub kept_entries: usize,
    pub complete: bool,
    pub resumed: bool,
    /// First per-entry failure that kept the pass from finishing cleanly. Fatal
    /// pass errors return an error instead of a report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_error: Option<String>,
    pub deleted: Vec<SweptRoot>,
    /// Paths in `deleted` found by the area-trash phase of a dry run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preview_trash_paths: Vec<PathBuf>,
    pub kept: Vec<SkippedRoot>,
    pub straggler_mode: StragglerMode,
    pub stragglers: Vec<StragglerCandidate>,
    /// True when the pass paused before finishing its straggler scan, so
    /// `stragglers` covers only the entries the pass actually inspected.
    pub straggler_scan_incomplete: bool,
    pub straggler_decisions: Vec<StragglerDecision>,
    pub excluded: Vec<ExcludedStraggler>,
    pub skill_refreshed: bool,
}

impl Barge {
    /// Read the account's maintenance configuration (`maintain-config.json`),
    /// returning defaults when the file is absent.
    pub fn maintain_config(&self) -> Result<MaintainConfig> {
        self.core.state.read_maintain_config()
    }

    /// Write the account's maintenance configuration (`maintain-config.json`).
    pub fn set_maintain_config(&self, config: &MaintainConfig) -> Result<()> {
        self.core.ensure_writable()?;
        let _lock = self.core.state.lock()?;
        self.core.state.write_maintain_config(config)
    }

    /// Run one bounded, idempotent housekeeping pass over every registered volume.
    ///
    /// Sweeps expired idle scratch roots (including on an attached RAM volume),
    /// inspects loose-scratch stragglers in registered scratch class folders,
    /// and reaps leftover entries in area `.trash/` folders, respecting holds and
    /// pins. Unless `options.dry_run` is true, runs at low I/O priority and
    /// records the result in `maintain.json`.
    pub fn maintain(&self, options: MaintainOptions) -> Result<MaintainReport> {
        maintain(&self.core, options, DEFAULT_STRAGGLER_MAX_ENTRIES, None)
    }

    /// Run one bounded housekeeping pass that stops when `cancel` is requested.
    ///
    /// A cancelled pass returns a refused error; a live pass still records the
    /// incomplete run so the next pass resumes from the saved cursor.
    pub fn maintain_with_cancel(
        &self,
        options: MaintainOptions,
        cancel: &MaintainCancel,
    ) -> Result<MaintainReport> {
        maintain(
            &self.core,
            options,
            DEFAULT_STRAGGLER_MAX_ENTRIES,
            Some(cancel),
        )
    }

    /// Test-only entry point allowing a deterministic straggler walk entry limit.
    #[cfg(any(test, feature = "testing"))]
    pub fn maintain_with_straggler_limit(
        &self,
        options: MaintainOptions,
        max_entries: usize,
    ) -> Result<MaintainReport> {
        maintain(&self.core, options, max_entries, None)
    }

    /// Read the most recent recorded maintenance run without writing state.
    pub fn last_maintain(&self) -> Result<Option<MaintainRun>> {
        Ok(self.maintain_state()?.and_then(|state| state.last_run))
    }

    /// Read the raw maintenance state without writing anything.
    pub fn maintain_state(&self) -> Result<Option<MaintainState>> {
        self.core.state.read_maintain_state()
    }

    /// Whether another process currently holds the maintenance lock. Opens the
    /// lock file read-only and never creates it, so read-only callers are safe.
    pub fn maintain_locked(&self) -> Result<bool> {
        self.core.state.maintain_locked()
    }
}

struct MaintainPass<'a> {
    bounded: BoundedSweep<'a>,
    config: &'a MaintainConfig,
    max_entries: usize,
    preview_trash_paths: Vec<PathBuf>,
    stragglers: Vec<StragglerCandidate>,
    straggler_decisions: Vec<StragglerDecision>,
    excluded: Vec<ExcludedStraggler>,
    /// True once a straggler scan segment has aborted with an error. The scan
    /// keeps going past the unreadable entry, but its totals are partial.
    straggler_scan_error: bool,
    /// First failed straggler inspection that was not a time-budget pause, so
    /// it is recorded in `maintain.json` and surfaced by `status` instead of a
    /// clean run.
    straggler_inspection_error: Option<Error>,
}

impl MaintainPass<'_> {
    fn record_straggler_error(&mut self, slot: &mut Option<Error>, error: Error) {
        self.straggler_scan_error = true;
        record_error(slot, error);
    }

    fn record_inspection_failure(&mut self, path: &Path, reason: &str) {
        self.straggler_scan_error = true;
        if self.straggler_inspection_error.is_none() {
            self.straggler_inspection_error = Some(Error::io_message(format!(
                "cannot inspect straggler {}: {reason}",
                path.display()
            )));
        }
    }

    fn remaining_straggler_summary(&self) -> (usize, u64, bool, usize) {
        let mut count = 0usize;
        let mut bytes = 0u64;
        let mut approximate = false;
        let mut pending = 0usize;
        for candidate in &self.stragglers {
            if matches!(
                candidate.action,
                StragglerAction::Reported
                    | StragglerAction::WouldDelete
                    | StragglerAction::Pending
                    | StragglerAction::Kept
            ) {
                count = count.saturating_add(1);
                bytes = bytes.saturating_add(candidate.bytes);
                approximate |= candidate.bytes_approximate;
                if candidate.action == StragglerAction::Pending {
                    pending = pending.saturating_add(1);
                }
            }
        }
        (count, bytes, approximate, pending)
    }
}

pub(crate) fn maintain(
    core: &Core,
    options: MaintainOptions,
    max_entries: usize,
    cancel: Option<&MaintainCancel>,
) -> Result<MaintainReport> {
    if options.budget.is_zero() {
        return Err(Error::usage("maintain budget must be positive"));
    }
    if options.budget > MAX_MAINTAIN_BUDGET {
        return Err(Error::usage(format!(
            "maintain budget must not exceed {} seconds (50 minutes)",
            MAX_MAINTAIN_BUDGET.as_secs()
        )));
    }
    if max_entries == 0 {
        return Err(Error::usage("straggler walk limit must be positive"));
    }
    if !options.dry_run {
        core.ensure_writable()?;
    }
    let _io_guard = (!options.dry_run).then(crate::os::low_io_priority);

    let _lock = if options.dry_run {
        None
    } else {
        match core.state.try_maintain_lock()? {
            Some(lock) => Some(lock),
            None => return Err(Error::refused("maintenance is already running")),
        }
    };

    let config = core.state.read_maintain_config()?;
    let previous = core.state.read_maintain_state()?;
    let resume_cursor = previous.as_ref().and_then(|state| state.cursor.clone());
    let state_extra = previous
        .as_ref()
        .map(|state| state.extra.clone())
        .unwrap_or_else(Extra::new);
    let resumed = resume_cursor.is_some();
    let started_unix_ms = core.clock.now_unix_ms();
    let monotonic_start = core.clock.now_monotonic();
    let deadline = monotonic_start
        .checked_add(options.budget)
        .unwrap_or_else(|| core.clock.now_monotonic() + Duration::from_secs(3600));
    let watchdog_deadline = deadline + options.watchdog_grace;

    let progress = Arc::new(WatchdogProgress::default());
    let watchdog_cursor = Arc::new(std::sync::Mutex::new(resume_cursor.clone()));
    let gate = Arc::new(WatchdogGate::default());
    // Start the watchdog while holding the lock, before publishing or starting
    // the pass. If thread creation fails, dropping the lock leaves no live run.
    let mut watchdog = if options.dry_run {
        None
    } else {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let watch = Watchdog {
            state: core.state.clone(),
            clock: core.clock.clone(),
            deadline: watchdog_deadline,
            started_unix_ms,
            resume_cursor: watchdog_cursor.clone(),
            state_extra: state_extra.clone(),
            straggler_mode: config.straggler_mode,
            straggler_grace_s: config.straggler_grace_s,
            progress: progress.clone(),
            gate: gate.clone(),
            budget: options.budget,
            grace: options.watchdog_grace,
            exit: options.watchdog_exit,
        };
        let handle = std::thread::Builder::new()
            .name("barge-maintain-watchdog".to_string())
            .spawn(move || watch.run(done_rx))
            .map_err(|source| {
                Error::io_message(format!("cannot start the maintain watchdog: {source}"))
            })?;
        Some(WatchdogHandle {
            handle,
            done: done_tx,
            gate: gate.clone(),
        })
    };
    // Mark the run as live only once the lock is held, so a competing
    // invocation that loses the race never publishes a marker. Cleared when
    // the run records its result; the atomic publish keeps the previous
    // record intact if this write fails and skips rename if the watchdog
    // already published an incomplete record.
    if !options.dry_run {
        let live_state = MaintainState {
            schema: MAINTAIN_STATE_SCHEMA.to_string(),
            last_run: previous.and_then(|state| state.last_run),
            cursor: resume_cursor.clone(),
            running_since_unix_ms: Some(started_unix_ms),
            extra: state_extra.clone(),
        };
        let wrote = match core
            .state
            .write_maintain_state_with(&live_state, |temp, dest| gate.publish_if_live(temp, dest))
        {
            Ok(wrote) => wrote,
            Err(error) => {
                stop_watchdog(watchdog.take());
                clear_test_probes();
                if gate.is_expired() {
                    return Err(budget_refused(options.budget, options.watchdog_grace));
                }
                return Err(error);
            }
        };
        if !wrote || gate.is_expired() {
            stop_watchdog(watchdog.take());
            clear_test_probes();
            return Err(budget_refused(options.budget, options.watchdog_grace));
        }
    }

    // Give sweeps the first four fifths; usage can use the time left. A
    // blocked usage syscall can no longer prevent the sweep from running.
    let sweep_deadline = if options.dry_run {
        deadline
    } else {
        deadline - options.budget / 5
    };
    let mut pass = MaintainPass {
        bounded: BoundedSweep::new(sweep_deadline, &*core.clock, progress.clone())
            .with_cancel(cancel),
        config: &config,
        max_entries,
        preview_trash_paths: Vec::new(),
        stragglers: Vec::new(),
        straggler_decisions: Vec::new(),
        excluded: Vec::new(),
        straggler_scan_error: false,
        straggler_inspection_error: None,
    };
    let mut result = run_pass(core, options.dry_run, resume_cursor.as_ref(), &mut pass);
    if let Some(inspection_error) = pass.straggler_inspection_error.take() {
        result = match result {
            Ok((cursor, None)) => Ok((cursor, Some(inspection_error))),
            Ok((cursor, Some(existing))) => {
                Ok((cursor, Some(combine_errors(existing, inspection_error))))
            }
            Err(existing) => Err(combine_errors(existing, inspection_error)),
        };
    }
    progress.store_report(
        &pass.bounded.report,
        pass.bounded
            .reclaimed_bytes()
            .saturating_sub(pass.bounded.report.deleted_bytes()),
    );
    if let Ok((cursor, _)) = &result {
        *watchdog_cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cursor.clone();
    }
    if gate.is_expired() {
        stop_watchdog(watchdog.take());
        clear_test_probes();
        return Err(budget_refused(options.budget, options.watchdog_grace));
    }
    let cancelled_before_usage = cancel.is_some_and(MaintainCancel::is_cancelled);
    let (usage_result, usage_duration_ms, usage_skipped) = if cancelled_before_usage {
        (None, None, false)
    } else {
        crate::usage::maintain_refresh(core, deadline, options.dry_run, &progress, cancel)
    };
    if let (Ok((_, error)), Some(Err(usage_error))) = (&mut result, usage_result) {
        // Usage errors do not hide the sweep result.
        record_error(error, usage_error);
    }
    if gate.is_expired() {
        stop_watchdog(watchdog.take());
        clear_test_probes();
        return Err(budget_refused(options.budget, options.watchdog_grace));
    }
    let finished_unix_ms = core.clock.now_unix_ms();
    let reclaimed_bytes = pass.bounded.reclaimed_bytes();
    let reclaimed_entries = pass.bounded.report.deleted.len();
    let kept_entries = pass.bounded.report.kept.len();
    let (straggler_count, straggler_bytes, straggler_bytes_approximate, straggler_pending_count) =
        pass.remaining_straggler_summary();
    let stragglers_excluded = pass.excluded.len();

    let persist = |complete: bool,
                   error: Option<String>,
                   budget_exceeded: bool,
                   cursor: Option<MaintainCursor>,
                   straggler_scan_incomplete: bool|
     -> MaintainState {
        MaintainState {
            schema: MAINTAIN_STATE_SCHEMA.to_string(),
            last_run: Some(MaintainRun {
                started_unix_ms,
                finished_unix_ms,
                reclaimed_bytes,
                reclaimed_entries,
                kept_entries,
                complete,
                usage_duration_ms,
                usage_skipped,
                error,
                budget_exceeded,
                straggler_mode: Some(config.straggler_mode),
                straggler_count: Some(straggler_count),
                straggler_bytes: Some(straggler_bytes),
                straggler_bytes_approximate,
                straggler_pending_count,
                straggler_scan_incomplete,
                stragglers_excluded: Some(stragglers_excluded),
                extra: Extra::new(),
            }),
            cursor,
            running_since_unix_ms: None,
            extra: state_extra.clone(),
        }
    };
    // If the watchdog fired during the pass, its incomplete record stands.
    if gate.is_expired() {
        stop_watchdog(watchdog.take());
        clear_test_probes();
        return Err(budget_refused(options.budget, options.watchdog_grace));
    }
    #[cfg(any(test, feature = "testing"))]
    if let Some(probe) = crate::testing::take_maintain_finalize_probe() {
        probe();
    }

    // Skill refresh is finalization I/O under the lock, so it runs with the
    // watchdog still armed. A refresh failure records like any pass error.
    let cancelled = cancel.is_some_and(MaintainCancel::is_cancelled);
    let fatal = result.is_err();
    let (mut complete, outcome_error, cursor, skill_refreshed) = if cancelled {
        let cursor = match result {
            Ok((next_cursor, _)) => next_cursor,
            Err(_) => resume_cursor,
        };
        (
            false,
            Some(Error::refused("maintenance was cancelled")),
            cursor,
            false,
        )
    } else {
        match result {
            Ok((next_cursor, None)) => {
                let skill = if options.dry_run {
                    Ok(false)
                } else {
                    (Barge { core: core.clone() }).refresh_installed_skill()
                };
                match skill {
                    Ok(refreshed) => (next_cursor.is_none(), None, next_cursor, refreshed),
                    Err(error) => (false, Some(error), next_cursor, false),
                }
            }
            Ok((next_cursor, Some(error))) => (false, Some(error), next_cursor, false),
            Err(error) => (false, Some(error), resume_cursor, false),
        }
    };
    let entry_error = pass.bounded.entry_error.take();
    if entry_error.is_some() {
        complete = false;
    }
    let entry_error_message = entry_error.as_ref().map(ToString::to_string);
    // Record every reason the pass produced, including a per-entry failure that
    // would otherwise be lost once another error is present.
    let state_error = match (&outcome_error, &entry_error) {
        (Some(existing), Some(entry)) => Some(combine_errors(existing.clone(), entry.clone())),
        (Some(existing), None) => Some(existing.clone()),
        (None, Some(entry)) => Some(entry.clone()),
        (None, None) => None,
    };
    // The straggler counts only cover inspected entries. A saved cursor means
    // the pass paused before finishing its scan; a fatal error means it never
    // ran to completion; a scan-segment error means part of the scan aborted
    // while the pass continued past it. Either way the scan is incomplete
    // (unless straggler sweeping is disabled entirely). Non-fatal errors
    // outside the straggler sweep leave the cursor empty, so a finished scan
    // still reports as complete.
    let straggler_scan_incomplete =
        config.straggler_grace_s > 0 && (cursor.is_some() || fatal || pass.straggler_scan_error);

    if !options.dry_run {
        if let Err(error) = core.state.write_maintain_state_with(
            &persist(
                complete,
                error_string(&state_error),
                false,
                cursor.clone(),
                straggler_scan_incomplete,
            ),
            |temp, dest| gate.publish_if_live(temp, dest),
        ) {
            stop_watchdog(watchdog.take());
            if gate.is_expired() {
                let _ = core.state.write_maintain_state(&persist(
                    false,
                    error_string(&state_error),
                    true,
                    cursor,
                    straggler_scan_incomplete,
                ));
                return Err(budget_refused(options.budget, options.watchdog_grace));
            }
            return Err(error);
        }
    }
    stop_watchdog(watchdog.take());
    if gate.is_expired() {
        // The watchdog fired during finalization and recorded its own
        // incomplete run; rewrite it with this pass's exact totals so the
        // record is accurate regardless of write ordering.
        if !options.dry_run {
            let _ = core.state.write_maintain_state(&persist(
                false,
                error_string(&state_error),
                true,
                cursor,
                straggler_scan_incomplete,
            ));
        }
        return Err(budget_refused(options.budget, options.watchdog_grace));
    }
    match (outcome_error, state_error) {
        (Some(_), Some(error)) | (Some(error), None) => Err(error),
        (None, _) => Ok(MaintainReport {
            dry_run: options.dry_run,
            started_unix_ms,
            finished_unix_ms,
            reclaimed_bytes,
            reclaimed_entries,
            kept_entries,
            complete,
            resumed,
            entry_error: entry_error_message,
            deleted: pass.bounded.report.deleted,
            preview_trash_paths: pass.preview_trash_paths,
            kept: pass.bounded.report.kept,
            straggler_mode: config.straggler_mode,
            stragglers: pass.stragglers,
            straggler_scan_incomplete,
            straggler_decisions: pass.straggler_decisions,
            excluded: pass.excluded,
            skill_refreshed,
        }),
    }
}

fn error_string(error: &Option<Error>) -> Option<String> {
    error.as_ref().map(ToString::to_string)
}

/// Combine two independent pass failures without dropping either reason. The
/// first error's kind is kept so the CLI's exit code still follows the primary
/// failure while `maintain.json` and status show both reasons.
fn combine_errors(first: Error, additional: Error) -> Error {
    Error::new(
        first.kind(),
        format!("{}; {}", first.message(), additional.message()),
    )
}

/// Coordinates `maintain.json` publication between the main pass and its
/// watchdog so an already-fired watchdog record is never overwritten by an
/// in-flight rename from the pass, without holding any lock across `sync_all`.
#[derive(Default)]
struct WatchdogGate {
    lock: Mutex<()>,
    expired: AtomicBool,
    finished: AtomicBool,
}

impl WatchdogGate {
    fn is_expired(&self) -> bool {
        self.expired.load(Ordering::SeqCst)
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    fn mark_finished(&self) {
        self.finished.store(true, Ordering::SeqCst);
    }

    fn mark_expired(&self) {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        self.expired.store(true, Ordering::SeqCst);
    }

    fn publish_if_live(&self, temp: &Path, dest: &Path) -> std::io::Result<bool> {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_expired() {
            return Ok(false);
        }
        fs::rename(temp, dest).map(|()| true)
    }

    /// Commit an already-fired watchdog record unconditionally so marking
    /// `finished` during the watchdog's `sync_all` never suppresses expiry.
    fn publish_from_watchdog(&self, temp: &Path, dest: &Path) -> std::io::Result<bool> {
        let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        fs::rename(temp, dest)?;
        self.expired.store(true, Ordering::SeqCst);
        Ok(true)
    }
}

fn clear_test_probes() {
    #[cfg(any(test, feature = "testing"))]
    {
        let _ = crate::testing::take_maintain_probe();
        let _ = crate::testing::take_maintain_finalize_probe();
        let _ = crate::testing::take_maintain_usage_probe();
    }
}

/// The live watchdog thread. Stopping it marks the pass finished, wakes the
/// thread and waits for it, so no maintain returns while its watchdog can
/// still fire.
struct WatchdogHandle {
    handle: std::thread::JoinHandle<()>,
    done: mpsc::Sender<()>,
    gate: Arc<WatchdogGate>,
}

impl WatchdogHandle {
    fn stop(self) {
        self.gate.mark_finished();
        let _ = self.done.send(());
        let _ = self.handle.join();
    }
}

fn stop_watchdog(watchdog: Option<WatchdogHandle>) {
    if let Some(handle) = watchdog {
        handle.stop();
    }
}

fn budget_refused(budget: Duration, grace: Duration) -> Error {
    Error::refused(budget_exceeded_message(budget, grace))
}

/// The hard budget: ends the process once budget plus grace has passed, even
/// when the main pass is stuck in a syscall. Trash-then-delete is resumable,
/// so an abrupt end leaves nothing half-claimed beyond what the next run
/// resumes from the saved cursor.
struct Watchdog {
    state: StateDir,
    clock: Arc<dyn crate::clock::Clock>,
    deadline: Instant,
    started_unix_ms: u64,
    resume_cursor: Arc<std::sync::Mutex<Option<MaintainCursor>>>,
    state_extra: Extra,
    straggler_mode: StragglerMode,
    straggler_grace_s: u64,
    progress: Arc<WatchdogProgress>,
    gate: Arc<WatchdogGate>,
    budget: Duration,
    grace: Duration,
    exit: bool,
}

impl Watchdog {
    fn wait_for_deadline(&self, done: &mpsc::Receiver<()>) -> bool {
        const INJECTED_CLOCK_POLL: Duration = Duration::from_millis(5);
        loop {
            let remaining = self
                .deadline
                .saturating_duration_since(self.clock.now_monotonic());
            if remaining.is_zero() {
                return false;
            }
            let wait = if self.clock.uses_realtime_monotonic() {
                remaining
            } else {
                remaining.min(INJECTED_CLOCK_POLL)
            };
            match done.recv_timeout(wait) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return true,
                Err(mpsc::RecvTimeoutError::Timeout) if self.clock.uses_realtime_monotonic() => {
                    return false
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn run(self, done: mpsc::Receiver<()>) {
        if self.wait_for_deadline(&done) || self.gate.is_finished() {
            return;
        }
        let finished_unix_ms = self.clock.now_unix_ms();
        let (reclaimed_bytes, reclaimed_entries, kept_entries) = self.progress.snapshot();
        let (usage_duration_ms, usage_skipped) = self.progress.usage_snapshot();
        let record = MaintainState {
            schema: MAINTAIN_STATE_SCHEMA.to_string(),
            last_run: Some(MaintainRun {
                started_unix_ms: self.started_unix_ms,
                finished_unix_ms,
                reclaimed_bytes,
                reclaimed_entries: usize::try_from(reclaimed_entries).unwrap_or(usize::MAX),
                kept_entries: usize::try_from(kept_entries).unwrap_or(usize::MAX),
                complete: false,
                usage_duration_ms,
                usage_skipped,
                error: None,
                budget_exceeded: true,
                straggler_mode: Some(self.straggler_mode),
                straggler_count: None,
                straggler_bytes: None,
                straggler_bytes_approximate: false,
                straggler_pending_count: 0,
                straggler_scan_incomplete: self.straggler_grace_s > 0,
                stragglers_excluded: None,
                extra: Extra::new(),
            }),
            cursor: self
                .resume_cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            running_since_unix_ms: None,
            extra: self.state_extra,
        };
        if self
            .state
            .write_maintain_state_with(&record, |temp, dest| {
                self.gate.publish_from_watchdog(temp, dest)
            })
            .is_err()
        {
            self.gate.mark_expired();
        }
        if self.gate.is_finished() {
            return;
        }
        if self.exit {
            eprintln!(
                "barge: {}",
                budget_exceeded_message(self.budget, self.grace)
            );
            std::process::exit(1);
        }
    }
}

fn budget_exceeded_message(budget: Duration, grace: Duration) -> String {
    format!(
        "maintain exceeded its time budget of {budget:?} (plus {grace:?} grace); recorded an incomplete run",
    )
}

fn record_error(slot: &mut Option<Error>, error: Error) {
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn run_pass(
    core: &Core,
    dry_run: bool,
    cursor: Option<&MaintainCursor>,
    pass: &mut MaintainPass<'_>,
) -> Result<(Option<MaintainCursor>, Option<Error>)> {
    #[cfg(any(test, feature = "testing"))]
    if let Some(probe) = crate::testing::take_maintain_probe() {
        probe();
    }
    let volumes = core.state.read_volumes()?;
    let layout = core.account_layout()?;
    let scratch_placement = layout.classes.get(&Class::Scratch).cloned();
    let mut area_records = core.state.read_areas()?;
    area_records.sort_by(|left, right| {
        (left.namespace.as_str(), left.name.as_str())
            .cmp(&(right.namespace.as_str(), right.name.as_str()))
    });

    let mut first_error = None;
    if pass.bounded.cancelled() {
        return Ok((cursor.cloned(), first_error));
    }
    let barge = Barge { core: core.clone() };
    let cursor_area_parts = cursor.map(|c| {
        (
            c.volume.as_str(),
            c.area.split_once('/').unwrap_or((c.area.as_str(), "")),
        )
    });

    for spec in &volumes {
        if pass.bounded.cancelled() {
            return Ok((cursor.cloned(), first_error));
        }
        if cursor.is_some_and(|c| spec.name.as_str() < c.volume.as_str()) {
            continue;
        }
        let volume = crate::Volume::new(core.clone(), spec.clone());
        let volume_state = match volume.state() {
            Ok(state) => state,
            Err(error) => {
                record_error(&mut first_error, error);
                continue;
            }
        };
        // Coordinate with RAM eject only when the RAM volume is actually attached.
        let _ram_lock = if !dry_run && spec.ram.is_some() && volume_state == VolumeState::Present {
            match volume.ram_lock(Mode::Shared) {
                Ok(lock) => lock,
                Err(error) => {
                    record_error(&mut first_error, error);
                    continue;
                }
            }
        } else {
            None
        };

        let matching_areas: Vec<&crate::area::AreaRecord> = area_records
            .iter()
            .filter(|record| record.volume == spec.name)
            .collect();

        let class_dir = if volume_state == VolumeState::Present {
            if spec.ram.is_some() {
                Some(volume.base().join(crate::scratch::NAMESPACE))
            } else {
                scratch_placement
                    .as_ref()
                    .filter(|placement| placement.volume == spec.name)
                    .map(|placement| volume.base().join(&placement.path))
            }
        } else {
            None
        };

        let resuming_class_stragglers =
            cursor.is_some_and(|c| c.volume == spec.name && c.class_stragglers);

        let mut covered_dirs = HashSet::new();
        if !resuming_class_stragglers {
            for record in &matching_areas {
                if cursor_area_parts.is_some_and(|(vol, ns_name)| {
                    vol == spec.name && (record.namespace.as_str(), record.name.as_str()) < ns_name
                }) {
                    continue;
                }
                let area = match barge.area_from_record((*record).clone()) {
                    Ok(area) => area,
                    Err(error) => {
                        record_error(&mut first_error, error);
                        continue;
                    }
                };
                if crate::scratch::is_scratch(&area) && volume_state == VolumeState::Present {
                    covered_dirs.insert(volume.base().join(area.record().effective_folder()));
                }
                let area_label = area.key().label();
                let area_cursor = cursor.filter(|c| c.volume == spec.name && c.area == area_label);
                if area_cursor.is_some_and(|c| c.phase == MaintainPhase::Done) {
                    continue;
                }
                if pass.bounded.expired() {
                    return Ok((
                        Some(MaintainCursor {
                            volume: spec.name.clone(),
                            area: area_label,
                            phase: MaintainPhase::Trash,
                            dir_index: None,
                            entry: None,
                            class_stragglers: false,
                        }),
                        first_error,
                    ));
                }

                if let Some(paused) = maintain_area(
                    &area,
                    class_dir.as_deref(),
                    dry_run,
                    area_cursor,
                    pass,
                    &mut first_error,
                ) {
                    return Ok((Some(paused), first_error));
                }
            }
        } else {
            for record in &matching_areas {
                if let Ok(area) = barge.area_from_record((*record).clone()) {
                    if crate::scratch::is_scratch(&area) && volume_state == VolumeState::Present {
                        covered_dirs.insert(volume.base().join(area.record().effective_folder()));
                    }
                }
            }
        }

        if let Some(class_dir) = &class_dir {
            if !dry_run && class_dir.is_dir() {
                match resume_straggler_trash(class_dir, &mut pass.bounded) {
                    Ok(true) => {
                        return Ok((
                            Some(MaintainCursor {
                                volume: spec.name.clone(),
                                area: String::new(),
                                phase: MaintainPhase::Stragglers,
                                dir_index: None,
                                entry: cursor
                                    .filter(|c| c.volume == spec.name && c.class_stragglers)
                                    .and_then(|c| c.entry.clone()),
                                class_stragglers: true,
                            }),
                            first_error,
                        ));
                    }
                    Ok(false) => {}
                    Err(error) => record_error(&mut first_error, error),
                }
            }
            if pass.config.straggler_grace_s > 0 && class_dir.is_dir() {
                let after_entry = cursor
                    .filter(|c| c.volume == spec.name && c.class_stragglers)
                    .and_then(|c| c.entry.as_deref());
                let mut last_entry = None;
                match sweep_class_stragglers(
                    class_dir,
                    &covered_dirs,
                    dry_run,
                    after_entry,
                    pass,
                    &mut last_entry,
                ) {
                    Ok(true) => {
                        return Ok((
                            Some(MaintainCursor {
                                volume: spec.name.clone(),
                                area: String::new(),
                                phase: MaintainPhase::Stragglers,
                                dir_index: None,
                                entry: last_entry.or_else(|| after_entry.map(str::to_string)),
                                class_stragglers: true,
                            }),
                            first_error,
                        ));
                    }
                    Ok(false) => {}
                    Err(error) => pass.record_straggler_error(&mut first_error, error),
                }
            }
        }
    }
    Ok((None, first_error))
}

fn maintain_area(
    area: &Area,
    class_dir: Option<&Path>,
    dry_run: bool,
    area_cursor: Option<&MaintainCursor>,
    pass: &mut MaintainPass<'_>,
    first_error: &mut Option<Error>,
) -> Option<MaintainCursor> {
    let volume_name = area.volume().name().to_string();
    let area_label = area.key().label();

    let run_trash = area_cursor.is_none_or(|c| c.phase == MaintainPhase::Trash);
    if run_trash {
        match area.search_dirs() {
            Ok(dirs) => {
                for (dir_index, (directory, _on_volume)) in dirs.into_iter().enumerate() {
                    if area_cursor
                        .and_then(|c| c.dir_index)
                        .is_some_and(|c| dir_index < c)
                    {
                        continue;
                    }
                    if !directory.exists() {
                        continue;
                    }
                    let after_entry = area_cursor
                        .filter(|c| c.dir_index == Some(dir_index))
                        .and_then(|c| c.entry.as_deref());
                    let mut last_entry = None;
                    let res = if dry_run {
                        let before = pass.bounded.report.deleted.len();
                        let result = dry_run_trash(
                            area,
                            &directory,
                            after_entry,
                            &mut pass.bounded,
                            &mut last_entry,
                        );
                        pass.preview_trash_paths.extend(
                            pass.bounded.report.deleted[before..]
                                .iter()
                                .map(|entry| entry.path.clone()),
                        );
                        result
                    } else {
                        sweep_trash_bounded(
                            area,
                            &directory,
                            after_entry,
                            &mut pass.bounded,
                            &mut last_entry,
                        )
                    };
                    match res {
                        Ok(true) => {
                            return Some(MaintainCursor {
                                volume: volume_name,
                                area: area_label,
                                phase: MaintainPhase::Trash,
                                dir_index: Some(dir_index),
                                entry: last_entry.or_else(|| after_entry.map(str::to_string)),
                                class_stragglers: false,
                            });
                        }
                        Ok(false) => {}
                        Err(error) => record_error(first_error, error),
                    }
                }
            }
            Err(error) => record_error(first_error, error),
        }
    }

    // Finish straggler claims an earlier pass moved into this area's
    // trash. Every area that creates such claims resumes them — scratch
    // areas through their class folder, proven creating leftovers in any
    // area through the creating sweep — or an interrupted deletion would
    // strand its wrapper where ordinary trash sweeping refuses it.
    if !dry_run {
        if let Ok(directories) = area.search_dirs() {
            for (directory, _on_volume) in directories {
                if !directory.is_dir() {
                    continue;
                }
                match resume_straggler_trash(&directory, &mut pass.bounded) {
                    Ok(true) => {
                        return Some(MaintainCursor {
                            volume: volume_name,
                            area: area_label,
                            phase: MaintainPhase::Stragglers,
                            dir_index: None,
                            entry: area_cursor
                                .filter(|cursor| cursor.phase == MaintainPhase::Stragglers)
                                .and_then(|cursor| cursor.entry.clone()),
                            class_stragglers: false,
                        });
                    }
                    Ok(false) => {}
                    Err(error) => record_error(first_error, error),
                }
            }
        }
    }

    if crate::scratch::is_scratch(area) {
        let run_scratch = area_cursor.is_none_or(|c| c.phase <= MaintainPhase::Scratch);
        if run_scratch {
            let after_entry = area_cursor
                .filter(|c| c.phase == MaintainPhase::Scratch)
                .and_then(|c| c.entry.as_deref());
            let mut last_entry = None;
            match sweep_scratch_bounded(area, dry_run, after_entry, pass, &mut last_entry) {
                Ok(true) => {
                    return Some(MaintainCursor {
                        volume: volume_name,
                        area: area_label,
                        phase: MaintainPhase::Scratch,
                        dir_index: None,
                        entry: last_entry.or_else(|| after_entry.map(str::to_string)),
                        class_stragglers: false,
                    });
                }
                Ok(false) => {}
                Err(error) => record_error(first_error, error),
            }
        }

        if pass.config.straggler_grace_s > 0 {
            let after_entry = area_cursor
                .filter(|c| c.phase == MaintainPhase::Stragglers)
                .and_then(|c| c.entry.as_deref());
            let mut last_entry = None;
            match sweep_area_stragglers(
                area,
                class_dir,
                dry_run,
                after_entry,
                pass,
                &mut last_entry,
            ) {
                Ok(true) => {
                    return Some(MaintainCursor {
                        volume: volume_name,
                        area: area_label,
                        phase: MaintainPhase::Stragglers,
                        dir_index: None,
                        entry: last_entry.or_else(|| after_entry.map(str::to_string)),
                        class_stragglers: false,
                    });
                }
                Ok(false) => {}
                Err(error) => pass.record_straggler_error(first_error, error),
            }
        }
    }

    // Half-created roots a crash left in any area (scratch or not) are reaped
    // like stragglers once past grace. This runs last in the area pass and is
    // not cursor-gated: on a resumed pass it simply re-examines the few
    // creating siblings, and a pause returns a Stragglers cursor, which no
    // earlier phase of a resumed pass still needs.
    if pass.config.straggler_grace_s > 0 {
        match sweep_creating_folders(area, dry_run, pass) {
            Ok(true) => {
                return Some(MaintainCursor {
                    volume: volume_name,
                    area: area_label,
                    phase: MaintainPhase::Stragglers,
                    dir_index: None,
                    entry: None,
                    class_stragglers: false,
                });
            }
            Ok(false) => {}
            Err(error) => pass.record_straggler_error(first_error, error),
        }
    }

    None
}

/// Reap creating siblings a crash left in this area's folders. A sibling
/// is touched only when proven: its published v1 marker names this area
/// and the ID in its name, or no marker was published but the ownership
/// file written as its first content still proves Barge made it (and it
/// holds nothing beyond Barge's own publish files). Everything else —
/// including the empty sibling a crash in the instant after creation
/// leaves — is left to the ordinary straggler rules. Runs in every area.
fn sweep_creating_folders(area: &Area, dry_run: bool, pass: &mut MaintainPass<'_>) -> Result<bool> {
    let key = area.key().label();
    for (directory, _on_volume) in area.search_dirs()? {
        if !is_real_dir(&directory) {
            continue;
        }
        for entry_path in sorted_dir_entries(&directory)? {
            if pass.bounded.expired() {
                return Ok(true);
            }
            let name = entry_name(&entry_path);
            if creating_id(&name).is_none() || !is_real_dir(&entry_path) {
                continue;
            }
            let proven =
                proven_creating_leftover(&directory, &name, &read_marker(&entry_path), &key);
            if !proven {
                continue;
            }
            // Capture the folder's identity with the classification. The
            // deletion revalidates both on the folder it actually opened,
            // so a replacement at this path is never claimed by mistake.
            let identity = fs::symlink_metadata(&entry_path)
                .map(|metadata| (metadata.dev(), metadata.ino()))
                .unwrap_or_default();
            let revalidate_key = key.clone();
            let revalidate = move |tree: &Tree, path: &Path| {
                creating_revalidated(tree, path, &revalidate_key, identity)
            };
            let result = process_straggler(
                &entry_path,
                &directory,
                Some(area),
                dry_run,
                pass,
                Some(&revalidate),
            );
            match result {
                Ok(StragglerStep::Continue) => {}
                Ok(StragglerStep::Pause | StragglerStep::PauseRetry) => return Ok(true),
                Err(error) => pass.bounded.keep_error(entry_path.clone(), error),
            }
            pass.bounded.did_work = true;
        }
    }
    Ok(false)
}

/// Whether the folder `tree` was opened on is still the proven half-created
/// root classified for `area_key`: same device and inode, and its proof —
/// the marker read through the opened descriptor, or the sibling's own
/// ownership file — still proves it.
fn creating_revalidated(tree: &Tree, path: &Path, area_key: &str, identity: (u64, u64)) -> bool {
    let opened = match tree.directory().metadata() {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    if (opened.dev(), opened.ino()) != identity {
        return false;
    }
    let Some(directory) = path.parent() else {
        return false;
    };
    proven_creating_leftover_in(
        tree.directory(),
        directory,
        &entry_name(path),
        &read_marker_in(tree.directory(), path),
        area_key,
    )
}

fn sweep_scratch_bounded(
    area: &Area,
    dry_run: bool,
    after_entry: Option<&str>,
    pass: &mut MaintainPass<'_>,
    last_entry: &mut Option<String>,
) -> Result<bool> {
    let now = pass.bounded.clock.now_unix_ms();
    for info in area.list_without_bytes()?.roots {
        if info.expires_unix_ms.is_none_or(|expires| expires > now) {
            continue;
        }
        let cursor_key = format!("{:020}:{}", info.created_unix_ms, info.id);
        if after_entry.is_some_and(|cursor| cursor_key.as_str() <= cursor) {
            continue;
        }
        if pass.bounded.expired() {
            return Ok(true);
        }
        let path = info.path.clone();
        if let Err(error) = area.evict_expired_root(info, dry_run, &mut pass.bounded.report) {
            pass.bounded.keep_error(path, error);
        }
        pass.bounded.did_work = true;
        *last_entry = Some(cursor_key);
    }
    Ok(false)
}

fn sweep_area_stragglers(
    area: &Area,
    class_dir: Option<&Path>,
    dry_run: bool,
    after_entry: Option<&str>,
    pass: &mut MaintainPass<'_>,
    last_entry: &mut Option<String>,
) -> Result<bool> {
    // Never touch anything outside Barge's registered scratch class folders.
    let Some(class_dir) = class_dir else {
        return Ok(false);
    };
    let area_dir = area.volume().base().join(area.record().effective_folder());
    let Ok(relative) = area_dir.strip_prefix(class_dir) else {
        return Ok(false);
    };
    if area.volume().state()? != VolumeState::Present || !area_dir.is_dir() {
        return Ok(false);
    }
    let prefix = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/");
    if let ExclusionMatch::Excluded(rule) = match_exclusion(&prefix, &pass.config.straggler_exclude)
    {
        if !after_entry.is_some_and(|cursor| prefix.as_str() <= cursor) {
            pass.excluded.push(ExcludedStraggler {
                path: area_dir,
                rule,
            });
            pass.bounded.did_work = true;
            *last_entry = Some(prefix);
        }
        return Ok(false);
    }
    let covered = HashSet::new();
    scan_straggler_dir(
        &area_dir,
        &prefix,
        &area_dir,
        Some(area),
        &covered,
        dry_run,
        after_entry,
        pass,
        last_entry,
    )
}

fn sweep_class_stragglers(
    class_dir: &Path,
    covered_dirs: &HashSet<PathBuf>,
    dry_run: bool,
    after_entry: Option<&str>,
    pass: &mut MaintainPass<'_>,
    last_entry: &mut Option<String>,
) -> Result<bool> {
    scan_straggler_dir(
        class_dir,
        "",
        class_dir,
        None,
        covered_dirs,
        dry_run,
        after_entry,
        pass,
        last_entry,
    )
}

/// Resume only straggler trees Barge moved into this trash folder. Their
/// synthetic root marker is the ownership proof; unrelated entries stay put.
fn resume_straggler_trash(parent: &Path, sweep: &mut BoundedSweep<'_>) -> Result<bool> {
    let trash = parent.join(TRASH_DIR);
    let metadata = match fs::symlink_metadata(&trash) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(Error::io(
                "cannot inspect straggler trash at",
                &trash,
                &error,
            ))
        }
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Ok(false);
    }

    for path in sorted_dir_entries(&trash)? {
        if sweep.expired() {
            return Ok(true);
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::io("cannot inspect", &path, &error)),
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let tree = match Tree::open(&path) {
            Ok(tree) => tree,
            Err(_error) if !path.exists() => continue,
            Err(error) => return Err(error),
        };
        let name = entry_name(&path);
        let marker = read_marker_in(tree.directory(), &path);
        let owned = matches!(
            &marker,
            MarkerRead::Valid(marker)
                if marker.schema == ADOPTED_ROOT_SCHEMA
                    && marker.area == STRAGGLER_TRASH_AREA
                    && marker.label == STRAGGLER_TRASH_LABEL
                    && marker.folder.as_deref() == Some(name.as_str())
        );
        if !owned {
            if matches!(&marker, MarkerRead::Missing) && name.starts_with(STRAGGLER_TRASH_PREFIX) {
                if !tree.try_lock_exclusive()? {
                    continue;
                }
                if tree.holds_only(&[])? {
                    match tree.remove_if_empty()? {
                        crate::os::tree::Reaped::Removed => {
                            sweep.report.deleted.push(SweptRoot { path, bytes: 0 });
                            sweep.did_work = true;
                        }
                        crate::os::tree::Reaped::Replaced | crate::os::tree::Reaped::HoldsEntry => {
                        }
                    }
                }
            }
            continue;
        }
        if !tree.try_lock_exclusive()? {
            sweep.report.kept.push(SkippedRoot {
                path,
                reason: "another sweep is deleting it".to_string(),
            });
            sweep.did_work = true;
            continue;
        }
        if sweep.expired() {
            return Ok(true);
        }
        let payload_path = path.join("payload");
        let payload_tree = match fs::symlink_metadata(&payload_path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                match Tree::open(&payload_path) {
                    Ok(tree) => Some(tree),
                    Err(_error) if !payload_path.exists() => None,
                    Err(error) => return Err(error),
                }
            }
            Ok(_) => {
                sweep.report.kept.push(SkippedRoot {
                    path,
                    reason: "the straggler payload is not a real directory".to_string(),
                });
                sweep.did_work = true;
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(Error::io("cannot inspect", &payload_path, &error)),
        };
        if let Some(payload) = payload_tree.as_ref() {
            // Inodes can be reused after a crash. Older claims and filesystems
            // without creation times cannot prove that this is the same folder.
            let claimed = match &marker {
                MarkerRead::Valid(marker) => payload_identity_from_marker(&marker.extra),
                _ => None,
            };
            let actual = payload
                .directory()
                .metadata()
                .ok()
                .and_then(|m| payload_identity(&m));
            if claimed.is_none() || actual != claimed {
                sweep.report.kept.push(SkippedRoot {
                    path,
                    reason: "the straggler payload changed after it was claimed or its identity is unavailable".to_string(),
                });
                sweep.did_work = true;
                continue;
            }
            if !payload.try_lock_exclusive()? {
                sweep.report.kept.push(SkippedRoot {
                    path,
                    reason: "the straggler payload is held".to_string(),
                });
                sweep.did_work = true;
                continue;
            }
        }
        let removed = tree.remove_until(sweep.deadline, sweep.clock)?;
        drop(payload_tree);
        if removed.paused {
            sweep.record_partial_bytes(removed.bytes);
            return Ok(true);
        }
        if removed.removed {
            sweep.report.deleted.push(SweptRoot {
                path,
                bytes: removed.bytes,
            });
        } else {
            sweep.report.kept.push(SkippedRoot {
                path,
                reason: crate::trash::stayed_reason(&removed),
            });
        }
        sweep.did_work = true;
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
fn scan_straggler_dir(
    dir: &Path,
    rel_prefix: &str,
    trash_parent: &Path,
    area: Option<&Area>,
    covered_dirs: &HashSet<PathBuf>,
    dry_run: bool,
    after_entry: Option<&str>,
    pass: &mut MaintainPass<'_>,
    last_entry: &mut Option<String>,
) -> Result<bool> {
    let entries = sorted_dir_entries(dir)?;
    for entry_path in entries {
        let name = entry_name(&entry_path);
        if matches!(name.as_str(), BARGE_DIR | TRASH_DIR) {
            continue;
        }
        // Inside an area, proven half-created roots are reaped by
        // `sweep_creating_folders`, which runs for every area; the scratch
        // straggler scan must not process them twice. Every other
        // creating-prefixed entry is an ordinary straggler here.
        if let Some(area) = area {
            if proven_creating_leftover(dir, &name, &read_marker(&entry_path), &area.key().label())
            {
                continue;
            }
        }
        if rel_prefix.is_empty() && name == ".preferred" {
            continue;
        }
        let rel_path = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if let Some(cursor) = after_entry {
            let descends = cursor.starts_with(&format!("{rel_path}/"));
            if !descends && rel_path.as_str() <= cursor {
                continue;
            }
        }
        if pass.bounded.expired() {
            return Ok(true);
        }
        if area.is_none() && covered_dirs.contains(&entry_path) {
            continue;
        }
        if area.is_none()
            && covered_dirs
                .iter()
                .any(|covered| covered.starts_with(&entry_path))
        {
            if is_real_dir(&entry_path)
                && scan_straggler_dir(
                    &entry_path,
                    &rel_path,
                    trash_parent,
                    None,
                    covered_dirs,
                    dry_run,
                    after_entry,
                    pass,
                    last_entry,
                )?
            {
                return Ok(true);
            }
            continue;
        }
        match match_exclusion(&rel_path, &pass.config.straggler_exclude) {
            ExclusionMatch::Excluded(rule) => {
                pass.excluded.push(ExcludedStraggler {
                    path: entry_path,
                    rule,
                });
                pass.bounded.did_work = true;
                *last_entry = Some(rel_path);
                continue;
            }
            ExclusionMatch::PrefixOfExcluded => {
                if is_real_dir(&entry_path) {
                    if scan_straggler_dir(
                        &entry_path,
                        &rel_path,
                        trash_parent,
                        area,
                        covered_dirs,
                        dry_run,
                        after_entry,
                        pass,
                        last_entry,
                    )? {
                        return Ok(true);
                    }
                    continue;
                }
            }
            ExclusionMatch::None => {}
        }
        if let Some(area) = area {
            if is_owned_area_root(area, &entry_path, &name) {
                continue;
            }
        }
        match process_straggler(&entry_path, trash_parent, area, dry_run, pass, None)? {
            StragglerStep::Continue => {}
            StragglerStep::Pause => {
                *last_entry = Some(rel_path);
                return Ok(true);
            }
            StragglerStep::PauseRetry => return Ok(true),
        }
        pass.bounded.did_work = true;
        *last_entry = Some(rel_path);
    }
    Ok(false)
}

/// What processing one straggler asks the directory scan to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StragglerStep {
    /// The entry was decided or kept; move on to its neighbour.
    Continue,
    /// Pause at the time budget; the saved cursor may move past this entry.
    Pause,
    /// Pause at the time budget after a non-budget inspection failure: leave the
    /// cursor before this entry so the next pass retries it.
    PauseRetry,
}

fn process_straggler(
    entry_path: &Path,
    trash_parent: &Path,
    area: Option<&Area>,
    dry_run: bool,
    pass: &mut MaintainPass<'_>,
    revalidate: Option<&Revalidate<'_>>,
) -> Result<StragglerStep> {
    if pass.bounded.cancelled() {
        return Ok(StragglerStep::Pause);
    }
    if let Some(reason) = straggler_protection_reason(entry_path, area)? {
        pass.bounded.report.kept.push(SkippedRoot {
            path: entry_path.to_path_buf(),
            reason,
        });
        pass.straggler_decisions.push(StragglerDecision {
            path: entry_path.to_path_buf(),
            inspection: StragglerInspection::Skipped,
            disposition: StragglerDisposition::Protected,
        });
        return Ok(StragglerStep::Continue);
    }

    let now_unix_ms = pass.bounded.clock.now_unix_ms();
    let grace_ms = pass.config.straggler_grace_s.saturating_mul(1000);
    let fresh_after_ms = now_unix_ms.saturating_sub(grace_ms);
    let walk = inspect_straggler(
        entry_path,
        pass.max_entries,
        fresh_after_ms,
        pass.bounded.deadline,
        pass.bounded.clock,
    );
    match walk.outcome {
        StragglerWalkOutcome::Gone => return Ok(StragglerStep::Continue),
        StragglerWalkOutcome::Symlink => {
            pass.bounded.report.kept.push(SkippedRoot {
                path: entry_path.to_path_buf(),
                reason: "a symbolic link, never followed".to_string(),
            });
            pass.straggler_decisions.push(StragglerDecision {
                path: entry_path.to_path_buf(),
                inspection: StragglerInspection::Skipped,
                disposition: StragglerDisposition::Protected,
            });
            return Ok(StragglerStep::Continue);
        }
        StragglerWalkOutcome::NotFileOrDir => {
            pass.bounded.report.kept.push(SkippedRoot {
                path: entry_path.to_path_buf(),
                reason: "not a file or folder".to_string(),
            });
            pass.straggler_decisions.push(StragglerDecision {
                path: entry_path.to_path_buf(),
                inspection: StragglerInspection::Skipped,
                disposition: StragglerDisposition::Protected,
            });
            return Ok(StragglerStep::Continue);
        }
        StragglerWalkOutcome::Incomplete(reason) => {
            let budget_reason = reason == "straggler walk exceeded time budget";
            // Classify by cause, not by whether the clock has since crossed the
            // deadline: an I/O, replacement or depth failure is still a reportable
            // inspection failure even when the pass must pause here.
            if !budget_reason {
                pass.record_inspection_failure(entry_path, &reason);
            }
            pass.bounded.report.kept.push(SkippedRoot {
                path: entry_path.to_path_buf(),
                reason: reason.clone(),
            });
            let age_s = now_unix_ms.saturating_sub(walk.newest_mtime_ms) / 1000;
            pass.stragglers.push(StragglerCandidate {
                path: entry_path.to_path_buf(),
                bytes: walk.bytes,
                bytes_approximate: true,
                age_s,
                action: StragglerAction::Pending,
                inspection: StragglerInspection::Incomplete,
            });
            pass.straggler_decisions.push(StragglerDecision {
                path: entry_path.to_path_buf(),
                inspection: StragglerInspection::Incomplete,
                disposition: StragglerDisposition::Pending,
            });
            if budget_reason {
                return Ok(StragglerStep::Pause);
            }
            if pass.bounded.cancelled() {
                return Ok(StragglerStep::Pause);
            }
            if pass.bounded.clock.now_monotonic() >= pass.bounded.deadline {
                return Ok(StragglerStep::PauseRetry);
            }
            return Ok(StragglerStep::Continue);
        }
        StragglerWalkOutcome::FreshSample => {
            pass.straggler_decisions.push(StragglerDecision {
                path: entry_path.to_path_buf(),
                inspection: StragglerInspection::Sample,
                disposition: StragglerDisposition::Fresh,
            });
            return Ok(StragglerStep::Continue);
        }
        StragglerWalkOutcome::Complete | StragglerWalkOutcome::IdleSample => {}
    }

    let inspection = if walk.sampled {
        StragglerInspection::Sample
    } else {
        StragglerInspection::Full
    };
    let age_ms = now_unix_ms.saturating_sub(walk.newest_mtime_ms);
    if age_ms <= grace_ms {
        pass.straggler_decisions.push(StragglerDecision {
            path: entry_path.to_path_buf(),
            inspection,
            disposition: StragglerDisposition::Fresh,
        });
        return Ok(StragglerStep::Continue);
    }

    if let Some(reason) = straggler_protection_reason(entry_path, area)? {
        pass.bounded.report.kept.push(SkippedRoot {
            path: entry_path.to_path_buf(),
            reason: reason.clone(),
        });
        pass.straggler_decisions.push(StragglerDecision {
            path: entry_path.to_path_buf(),
            inspection,
            disposition: StragglerDisposition::Protected,
        });
        return Ok(StragglerStep::Continue);
    }
    pass.straggler_decisions.push(StragglerDecision {
        path: entry_path.to_path_buf(),
        inspection,
        disposition: StragglerDisposition::Expired,
    });

    let age_s = age_ms / 1000;
    if dry_run || pass.config.straggler_mode == StragglerMode::Report {
        let action = match pass.config.straggler_mode {
            StragglerMode::Report => StragglerAction::Reported,
            StragglerMode::Delete => StragglerAction::WouldDelete,
        };
        pass.stragglers.push(StragglerCandidate {
            path: entry_path.to_path_buf(),
            bytes: walk.bytes,
            bytes_approximate: inspection == StragglerInspection::Sample,
            age_s,
            action,
            inspection,
        });
        return Ok(StragglerStep::Continue);
    }

    let outcome = match delete_straggler(entry_path, trash_parent, area, &pass.bounded, revalidate)
    {
        Ok(outcome) => outcome,
        Err(error) => {
            pass.bounded.keep_error(entry_path.to_path_buf(), error);
            pass.stragglers.push(StragglerCandidate {
                path: entry_path.to_path_buf(),
                bytes: walk.bytes,
                bytes_approximate: inspection == StragglerInspection::Sample,
                age_s,
                action: StragglerAction::Kept,
                inspection,
            });
            return Ok(StragglerStep::Continue);
        }
    };
    match outcome {
        DeleteOutcome::Gone => {}
        DeleteOutcome::Kept(reason) => {
            pass.bounded.report.kept.push(SkippedRoot {
                path: entry_path.to_path_buf(),
                reason,
            });
            pass.stragglers.push(StragglerCandidate {
                path: entry_path.to_path_buf(),
                bytes: walk.bytes,
                bytes_approximate: inspection == StragglerInspection::Sample,
                age_s,
                action: StragglerAction::Kept,
                inspection,
            });
        }
        DeleteOutcome::Paused { bytes } => {
            pass.bounded.record_partial_bytes(bytes);
            pass.stragglers.push(StragglerCandidate {
                path: entry_path.to_path_buf(),
                bytes,
                bytes_approximate: true,
                age_s,
                action: StragglerAction::Pending,
                inspection,
            });
            return Ok(StragglerStep::Pause);
        }
        DeleteOutcome::Deleted { trash_path, bytes } => {
            pass.bounded.report.deleted.push(SweptRoot {
                path: trash_path,
                bytes,
            });
            pass.stragglers.push(StragglerCandidate {
                path: entry_path.to_path_buf(),
                bytes,
                bytes_approximate: false,
                age_s,
                action: StragglerAction::Deleted,
                inspection,
            });
        }
    }
    Ok(StragglerStep::Continue)
}

/// Revalidation run on the opened tree, under its lock, immediately before
/// a folder classified by its contents is claimed for deletion.
type Revalidate<'a> = dyn Fn(&Tree, &Path) -> bool + 'a;

#[cfg(test)]
thread_local! {
    /// Runs after revalidation, immediately before a classified folder is
    /// claimed, so a test can replace it in that last window.
    static BEFORE_CLAIM_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[derive(Debug)]
enum DeleteOutcome {
    Gone,
    Kept(String),
    Paused { bytes: u64 },
    Deleted { trash_path: PathBuf, bytes: u64 },
}

fn delete_straggler(
    entry_path: &Path,
    trash_parent: &Path,
    area: Option<&Area>,
    sweep: &BoundedSweep<'_>,
    revalidate: Option<&Revalidate<'_>>,
) -> Result<DeleteOutcome> {
    delete_straggler_with_identity(
        entry_path,
        trash_parent,
        area,
        sweep,
        revalidate,
        payload_identity,
    )
}

fn delete_straggler_with_identity(
    entry_path: &Path,
    trash_parent: &Path,
    area: Option<&Area>,
    sweep: &BoundedSweep<'_>,
    revalidate: Option<&Revalidate<'_>>,
    identity_of: fn(&fs::Metadata) -> Option<PayloadIdentity>,
) -> Result<DeleteOutcome> {
    if sweep.cancelled() || sweep.clock.now_monotonic() >= sweep.deadline {
        return Ok(DeleteOutcome::Paused { bytes: 0 });
    }
    let _area_lock = match area {
        Some(area) => {
            area.ensure_layout(trash_parent)?;
            match AreaLock::try_acquire(trash_parent)? {
                Some(lock) => Some(lock),
                None => match AreaLock::acquire_within(trash_parent, sweep.lock_wait())? {
                    Some(lock) => Some(lock),
                    None => return Ok(DeleteOutcome::Kept(AREA_LOCK_SKIPPED_REASON.to_string())),
                },
            }
        }
        None => None,
    };
    let metadata = match fs::symlink_metadata(entry_path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DeleteOutcome::Gone)
        }
        Err(source) => return Err(Error::io("cannot inspect", entry_path, &source)),
    };
    if metadata.file_type().is_symlink() {
        return Ok(DeleteOutcome::Kept(
            "a symbolic link, never followed".to_string(),
        ));
    }

    let trash_dir = trash_parent.join(TRASH_DIR);
    if metadata.is_dir() {
        let tree = match Tree::open(entry_path) {
            Ok(tree) => tree,
            Err(_error) if !entry_path.exists() => return Ok(DeleteOutcome::Gone),
            Err(error) => return Err(error),
        };
        if !tree.try_lock_exclusive()? {
            return Ok(DeleteOutcome::Kept("held".to_string()));
        }
        if let Some(area) = area {
            let name = entry_name(entry_path);
            if matches!(
                read_marker_in(tree.directory(), entry_path),
                MarkerRead::Valid(marker)
                    if marker.area == area.key().label() && name == marker_folder(&marker)
            ) {
                return Ok(DeleteOutcome::Kept(
                    "became an owned root before sweep".to_string(),
                ));
            }
            if let Some(reason) = marker_protection_reason(entry_path, Some(area))? {
                return Ok(DeleteOutcome::Kept(reason));
            }
        }
        // A caller that classified this folder by its contents (a proven
        // creating leftover) revalidates ownership and identity on the
        // folder actually opened, still under its lock, immediately
        // before it is claimed: a replacement at this path is kept.
        let Some(claimed_identity) = tree
            .directory()
            .metadata()
            .ok()
            .and_then(|metadata| identity_of(&metadata))
        else {
            return Ok(DeleteOutcome::Kept(
                "cannot identify straggler payload for a resumable claim".to_string(),
            ));
        };
        if let Some(revalidate) = revalidate {
            if !revalidate(&tree, entry_path) {
                return Ok(DeleteOutcome::Kept(
                    "changed while maintain was inspecting it".to_string(),
                ));
            }
        }
        #[cfg(test)]
        BEFORE_CLAIM_HOOK.with(|hook| {
            let callback = hook.borrow_mut().take();
            if let Some(hook) = callback {
                hook();
            }
        });
        let (tree, _source_tree, trash_path) = move_straggler_tree_to_trash(
            tree,
            entry_path,
            &trash_dir,
            sweep.clock.now_unix_ms(),
            claimed_identity,
        )?;
        // The claim renames by path, so verify the payload that landed in
        // the wrapper is still the opened folder. A replacement swapped in
        // after revalidation is renamed back to its path and kept; the
        // wrapper goes with it. If the rollback rename fails, the wrapper
        // (whose marker records the claimed identity) stays for a later
        // pass to refuse, never to delete blindly.
        if revalidate.is_some() {
            let payload = trash_path.join("payload");
            let actual = fs::symlink_metadata(&payload)
                .ok()
                .and_then(|metadata| payload_identity(&metadata));
            if actual != Some(claimed_identity) {
                let rolled_back = crate::os::rename_no_replace(&payload, entry_path).is_ok();
                if rolled_back {
                    let _ = fs::remove_file(trash_path.join(MARKER_NAME));
                    let _ = fs::remove_dir(&trash_path);
                }
                drop(tree);
                drop(_area_lock);
                return Ok(DeleteOutcome::Kept(
                    "changed while maintain was inspecting it".to_string(),
                ));
            }
        }
        drop(_area_lock);
        let removed = tree.remove_until(sweep.deadline, sweep.clock)?;
        if area.is_none() && removed.removed {
            let _ = fs::remove_dir(&trash_dir);
        }
        if removed.paused {
            return Ok(DeleteOutcome::Paused {
                bytes: removed.bytes,
            });
        }
        if removed.removed {
            return Ok(DeleteOutcome::Deleted {
                trash_path,
                bytes: removed.bytes,
            });
        }
        return Ok(DeleteOutcome::Kept(crate::trash::stayed_reason(&removed)));
    }

    if metadata.is_file() {
        let file = match crate::os::open_regular_nofollow(entry_path) {
            Ok(file) => file,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DeleteOutcome::Gone)
            }
            Err(source) => return Err(Error::io("cannot open", entry_path, &source)),
        };
        if !crate::os::flock(&file, Mode::Exclusive, false)? {
            return Ok(DeleteOutcome::Kept("held".to_string()));
        }
        // Dropping the guard below unlocks explicitly, so a descriptor a
        // fork inherited cannot keep this file held past the deletion.
        let file = crate::os::LockHold::new(file);
        let bytes = file
            .file()
            .metadata()
            .map(|meta| {
                use std::os::unix::fs::MetadataExt;
                meta.blocks().saturating_mul(512)
            })
            .unwrap_or(0);
        let trash_path = rename_into_trash(entry_path, &trash_dir)?;
        drop(_area_lock);
        drop(file);
        match fs::remove_file(&trash_path) {
            Ok(()) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(Error::io("cannot remove", &trash_path, &source)),
        }
        if area.is_none() {
            let _ = fs::remove_dir(&trash_dir);
        }
        return Ok(DeleteOutcome::Deleted { trash_path, bytes });
    }

    Ok(DeleteOutcome::Kept("not a file or folder".to_string()))
}

// Birth time survives renames and content removal; ctime does not.
type PayloadIdentity = (u64, u64, u64, u64);

fn payload_identity(metadata: &fs::Metadata) -> Option<PayloadIdentity> {
    let created = metadata.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((
        metadata.dev(),
        metadata.ino(),
        created.as_secs(),
        u64::from(created.subsec_nanos()),
    ))
}

fn payload_identity_from_marker(extra: &Extra) -> Option<PayloadIdentity> {
    Some((
        extra.get("payload_dev")?.as_u64()?,
        extra.get("payload_ino")?.as_u64()?,
        extra.get("payload_created_s")?.as_u64()?,
        extra.get("payload_created_ns")?.as_u64()?,
    ))
}

/// Move a loose tree under a marker-bearing wrapper so a later pass can
/// distinguish this deletion from unrelated entries in `.trash/`.
fn move_straggler_tree_to_trash(
    source_tree: Tree,
    entry_path: &Path,
    trash_dir: &Path,
    created_unix_ms: u64,
    identity: PayloadIdentity,
) -> Result<(Tree, Tree, PathBuf)> {
    match fs::symlink_metadata(trash_dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err(Error::refused("straggler trash is not a directory")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(trash_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Error::io("cannot create the trash at", trash_dir, &error))
                }
            }
            let metadata = fs::symlink_metadata(trash_dir).map_err(|error| {
                Error::io("cannot inspect straggler trash at", trash_dir, &error)
            })?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(Error::refused("straggler trash is not a directory"));
            }
        }
        Err(error) => {
            return Err(Error::io(
                "cannot inspect straggler trash at",
                trash_dir,
                &error,
            ))
        }
    }

    let mut extra = Extra::new();
    for (key, value) in [
        ("payload_dev", identity.0),
        ("payload_ino", identity.1),
        ("payload_created_s", identity.2),
        ("payload_created_ns", identity.3),
    ] {
        extra.insert(key.to_string(), serde_json::Value::from(value));
    }
    let id = crate::root::mint_id()?;
    let folder = format!("{STRAGGLER_TRASH_PREFIX}{id}");
    let trash_path = trash_dir.join(&folder);
    fs::create_dir(&trash_path)
        .map_err(|error| Error::io("cannot create a straggler claim at", &trash_path, &error))?;
    let marker = RootMarker {
        schema: ADOPTED_ROOT_SCHEMA.to_string(),
        area: STRAGGLER_TRASH_AREA.to_string(),
        id,
        label: STRAGGLER_TRASH_LABEL.to_string(),
        created_unix_ms,
        expires_unix_ms: None,
        folder: Some(folder),
        extra,
    };
    if let Err(error) = write_marker(&trash_path, &marker) {
        let _ = fs::remove_dir(&trash_path);
        return Err(error);
    }
    let payload = trash_path.join("payload");
    if let Err(error) = crate::claim_permissions::rename_with_owner_write(
        source_tree.directory(),
        entry_path,
        &payload,
    ) {
        let _ = fs::remove_file(trash_path.join(MARKER_NAME));
        let _ = fs::remove_dir(&trash_path);
        return Err(Error::io("cannot move straggler to", &payload, &error));
    }
    let tree = Tree::open(&trash_path).map_err(|error| {
        Error::new(
            error.kind(),
            format!(
                "{}; straggler remains at {}",
                error.message(),
                trash_path.display()
            ),
        )
    })?;
    Ok((tree, source_tree, trash_path))
}

fn rename_into_trash(entry_path: &Path, trash_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(trash_dir)
        .map_err(|source| Error::io("cannot create the trash at", trash_dir, &source))?;
    let name = entry_path.file_name().ok_or_else(|| {
        Error::unknown_state(format!("{} has no file name", entry_path.display()))
    })?;
    let mut counter = 0_u64;
    loop {
        let candidate = if counter == 0 {
            trash_dir.join(name)
        } else {
            let mut suffixed = OsString::from(name);
            suffixed.push(format!(".{counter}"));
            trash_dir.join(suffixed)
        };
        counter += 1;
        match crate::os::rename_no_replace(entry_path, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(Error::io("cannot move straggler to", &candidate, &source)),
        }
    }
}

fn straggler_protection_reason(entry_path: &Path, area: Option<&Area>) -> Result<Option<String>> {
    if let Some(reason) = marker_protection_reason(entry_path, area)? {
        return Ok(Some(reason));
    }
    let metadata = match fs::symlink_metadata(entry_path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::io("cannot inspect", entry_path, &source)),
    };
    if metadata.file_type().is_symlink() {
        return Ok(Some("a symbolic link, never followed".to_string()));
    }
    if metadata.is_dir() {
        if let MarkerRead::Valid(marker) = read_marker(entry_path) {
            // A creating sibling whose Barge-created (v1) marker names its
            // own ID is Barge's half-made root, never a published one: past
            // grace it is reaped like any other straggler instead of being
            // protected by its marker. An adopted (v2) root that merely uses
            // the prefix as its caller-chosen name stays protected.
            let creating_leftover = entry_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| is_creating_leftover(name, &marker));
            if !creating_leftover {
                return Ok(Some("a Barge root marker protects the folder".to_string()));
            }
        }
        let tree = Tree::open(entry_path)?;
        if !tree.try_lock_exclusive()? {
            return Ok(Some("held".to_string()));
        }
    } else if metadata.is_file() {
        let file = crate::os::open_regular_nofollow(entry_path)
            .map_err(|source| Error::io("cannot open", entry_path, &source))?;
        if file_is_held(file)? {
            return Ok(Some("held".to_string()));
        }
    }
    Ok(None)
}

/// Whether `file`'s lock is already held, taking it only to read it. The
/// momentary lock unlocks explicitly on return, so a forked child's copy of
/// this descriptor cannot keep the file reading as held for later sweeps.
fn file_is_held(file: fs::File) -> Result<bool> {
    let hold = crate::os::LockHold::new(file);
    Ok(!crate::os::flock(hold.file(), Mode::Exclusive, false)?)
}

fn marker_protection_reason(entry_path: &Path, area: Option<&Area>) -> Result<Option<String>> {
    let Some(area) = area else {
        return Ok(None);
    };
    let Some(parent) = entry_path.parent() else {
        return Ok(None);
    };
    if let MarkerRead::Valid(marker) = read_marker(entry_path) {
        let lock_path = parent
            .join(BARGE_DIR)
            .join(LOCKS_DIR)
            .join(format!("{}.lock", marker.id));
        if hold::is_locked(&lock_path)? {
            return Ok(Some("held".to_string()));
        }
        if pin_state(parent, &marker.id).unwrap_or(true) {
            return Ok(Some("pinned".to_string()));
        }
        if marker.area != area.key().label() {
            return Ok(Some(format!("its marker belongs to area {}", marker.area)));
        }
    }
    Ok(None)
}

fn is_owned_area_root(area: &Area, entry_path: &Path, name: &str) -> bool {
    if !is_real_dir(entry_path) {
        return false;
    }
    matches!(
        read_marker(entry_path),
        MarkerRead::Valid(marker)
            if marker.area == area.key().label() && name == marker_folder(&marker)
    )
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
}

enum ExclusionMatch {
    None,
    PrefixOfExcluded,
    Excluded(String),
}

fn match_exclusion(rel_path: &str, exclusions: &[String]) -> ExclusionMatch {
    let path_parts: Vec<&str> = rel_path.split('/').collect();
    for rule in exclusions {
        let rule_parts: Vec<&str> = rule.split('/').collect();
        let is_glob = rule.contains(['*', '?']);
        if glob_match_segments(&rule_parts, &path_parts)
            || (!is_glob && rel_path.starts_with(&format!("{rule}/")))
            || (is_glob && glob_match_prefix(&rule_parts, &path_parts))
        {
            return ExclusionMatch::Excluded(rule.clone());
        }
    }
    for rule in exclusions {
        let rule_parts: Vec<&str> = rule.split('/').collect();
        if path_is_ancestor_of_rule(&path_parts, &rule_parts) {
            return ExclusionMatch::PrefixOfExcluded;
        }
    }
    ExclusionMatch::None
}

fn glob_match_prefix(rule_parts: &[&str], path_parts: &[&str]) -> bool {
    path_parts.len() > rule_parts.len()
        && glob_match_segments(rule_parts, &path_parts[..rule_parts.len()])
}

fn path_is_ancestor_of_rule(path_parts: &[&str], rule_parts: &[&str]) -> bool {
    if rule_parts.contains(&"**") {
        return true;
    }
    path_parts.len() < rule_parts.len()
        && glob_match_segments(&rule_parts[..path_parts.len()], path_parts)
}

fn glob_match_segments(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            glob_match_segments(&pattern[1..], path)
                || (!path.is_empty() && glob_match_segments(pattern, &path[1..]))
        }
        (Some(p), Some(s)) => {
            glob_match_segment(p.as_bytes(), s.as_bytes())
                && glob_match_segments(&pattern[1..], &path[1..])
        }
        _ => false,
    }
}

fn glob_match_segment(pattern: &[u8], text: &[u8]) -> bool {
    match (pattern.first(), text.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            glob_match_segment(&pattern[1..], text)
                || (!text.is_empty() && glob_match_segment(pattern, &text[1..]))
        }
        (Some(b'?'), Some(_)) => glob_match_segment(&pattern[1..], &text[1..]),
        (Some(a), Some(b)) if a == b => glob_match_segment(&pattern[1..], &text[1..]),
        _ => false,
    }
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(Error::io("cannot list", dir, &source)),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| Error::io("cannot read entry in", dir, &source))?;
        paths.push(entry.path());
    }
    paths.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok(paths)
}

fn entry_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn move_test_straggler_to_trash(
        tree: Tree,
        path: &Path,
        trash: &Path,
        created: u64,
    ) -> Result<(Tree, Tree, PathBuf)> {
        let identity = payload_identity(&tree.directory().metadata().unwrap()).unwrap();
        move_straggler_tree_to_trash(tree, path, trash, created, identity)
    }

    #[test]
    fn failed_claim_keeps_entry_and_continues_the_pass() {
        use crate::{Absent, Class, FakeOs, ManualClock, Placement, VolumeRegistration};
        let temp = crate::testing::TempDir::new("maintain-claim-failure").unwrap();
        let mount = temp.folder("mount").unwrap();
        let state = temp.folder("state").unwrap();
        let os = Arc::new(FakeOs::with_volume(
            &mount,
            "11111111-2222-3333-4444-555555555555",
            50 << 30,
        ));
        let clock = Arc::new(ManualClock::new(10_000_000_000));
        let barge = Barge::open_with(&state, os, clock).unwrap();
        barge
            .register_volume(VolumeRegistration::new("test", &mount))
            .unwrap();
        barge
            .set_layout(
                Class::Scratch,
                Placement {
                    volume: "test".into(),
                    path: "scratch".into(),
                    absent: Absent::Fail,
                    extra: Default::default(),
                },
            )
            .unwrap();
        let parent = mount.join("scratch");
        fs::create_dir_all(&parent).unwrap();
        let denied = parent.join("aaa-denied");
        let neighbour = parent.join("bbb-neighbour");
        for path in [&denied, &neighbour] {
            fs::create_dir(path).unwrap();
            let file = fs::File::open(path).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1)))
                .unwrap();
        }
        barge
            .set_maintain_config(&MaintainConfig {
                straggler_mode: StragglerMode::Delete,
                straggler_grace_s: 1,
                ..Default::default()
            })
            .unwrap();
        crate::claim_permissions::DENIED_PATH
            .with(|path| *path.borrow_mut() = Some(denied.clone()));
        let report = barge.maintain(MaintainOptions::new()).unwrap();
        crate::claim_permissions::DENIED_PATH.with(|path| *path.borrow_mut() = None);
        assert!(!report.complete);
        assert!(
            report
                .entry_error
                .as_deref()
                .is_some_and(|error| error.contains("simulated foreign owner")),
            "per-entry failure should be carried in the report: {report:?}"
        );
        assert!(denied.exists());
        assert!(!neighbour.exists());
        assert!(report
            .kept
            .iter()
            .any(|item| item.path == denied && item.reason.contains("simulated foreign owner")));
        assert!(barge.last_maintain().unwrap().unwrap().error.is_some());
    }

    #[test]
    fn straggler_without_creation_time_is_kept() {
        let temp = crate::testing::TempDir::new("maintain-no-creation-time").unwrap();
        let parent = temp.path().join("scratch");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("loose");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("data"), b"keep").unwrap();
        let clock = crate::clock::SystemClock;
        let sweep = BoundedSweep::new(
            Instant::now() + Duration::from_secs(30),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        let result =
            delete_straggler_with_identity(&path, &parent, None, &sweep, None, |_| None).unwrap();
        assert!(
            matches!(result, DeleteOutcome::Kept(reason) if reason.contains("cannot identify"))
        );
        assert_eq!(fs::read(path.join("data")).unwrap(), b"keep");
        assert!(!parent.join(TRASH_DIR).exists());
    }

    #[test]
    fn inspection_failure_at_deadline_is_recorded_and_retried() {
        let temp = crate::testing::TempDir::new("maintain-deadline-inspection").unwrap();
        let parent = temp.path().join("scratch");
        fs::create_dir(&parent).unwrap();
        let deep = parent.join("too-deep");
        fs::create_dir(&deep).unwrap();
        let mut paths = vec![deep.clone()];
        let mut leaf = deep.clone();
        for _ in 0..132 {
            leaf = leaf.join("d");
            fs::create_dir(&leaf).unwrap();
            paths.push(leaf.clone());
        }
        let old = UNIX_EPOCH + Duration::from_secs(1);
        for path in paths.iter().rev() {
            fs::File::open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
        let config = MaintainConfig {
            straggler_mode: StragglerMode::Delete,
            straggler_grace_s: 1,
            ..Default::default()
        };
        let clock = crate::clock::ManualClock::new(10_000_000_000);
        let sweep = BoundedSweep::new(
            Instant::now() - Duration::from_secs(1),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        let mut pass = MaintainPass {
            bounded: sweep,
            config: &config,
            max_entries: DEFAULT_STRAGGLER_MAX_ENTRIES,
            preview_trash_paths: Vec::new(),
            stragglers: Vec::new(),
            straggler_decisions: Vec::new(),
            excluded: Vec::new(),
            straggler_scan_error: false,
            straggler_inspection_error: None,
        };

        let step = process_straggler(&deep, &parent, None, false, &mut pass, None).unwrap();

        assert_eq!(
            step,
            StragglerStep::PauseRetry,
            "failed entry must be retried"
        );
        assert!(pass.straggler_scan_error);
        let error = pass
            .straggler_inspection_error
            .as_ref()
            .expect("non-budget failure must be recorded even at the deadline");
        assert!(error.message().contains("too-deep"), "{error}");
        assert!(error.message().contains("exceeds max depth"), "{error}");
        assert_eq!(pass.stragglers.len(), 1);
        assert_eq!(pass.stragglers[0].action, StragglerAction::Pending);
        assert!(deep.exists());
    }

    #[test]
    fn file_probe_releases_despite_a_duplicate_descriptor() {
        let temp = crate::testing::TempDir::new("maintain-file-probe").unwrap();
        let path = temp.path().join("straggler.bin");
        fs::write(&path, b"data").unwrap();
        let file = crate::os::open_regular_nofollow(&path).unwrap();
        // A duplicate of the probe's own descriptor, as a forked child would
        // hold it across the probe call until it execs.
        let inherited = file.try_clone().unwrap();
        assert!(!file_is_held(file).unwrap());
        // The probe's momentary lock must be gone even though the duplicate
        // is still open: only its explicit unlock releases it, so this fails
        // on a probe that releases by closing alone.
        let probe = crate::os::open_regular_nofollow(&path).unwrap();
        assert!(
            crate::os::flock(&probe, Mode::Exclusive, false).unwrap(),
            "a duplicate of the probe descriptor kept the straggler file held"
        );
        drop(inherited);
    }

    #[test]
    fn resumed_straggler_trash_respects_a_hold_on_its_payload() {
        let temp = crate::testing::TempDir::new("maintain-straggler-payload-hold").unwrap();
        let parent = temp.path().join("scratch");
        fs::create_dir(&parent).unwrap();
        let source = parent.join("loose-old");
        fs::create_dir(&source).unwrap();
        for name in ["first.bin", "second.bin"] {
            fs::write(source.join(name), vec![b'x'; 1024]).unwrap();
        }

        let source_tree = Tree::open(&source).unwrap();
        // `try_lock_exclusive` unlocks explicitly on drop; a raw flock on the
        // descriptor would release only on close, which a child forked by a
        // parallel test can outlive.
        assert!(source_tree.try_lock_exclusive().unwrap());
        let (trash_tree, source_tree, trash_path) =
            move_test_straggler_to_trash(source_tree, &source, &parent.join(TRASH_DIR), 1_000)
                .unwrap();
        drop(trash_tree);
        // A later process sees only the marker-bearing wrapper in `.trash/`.
        drop(source_tree);

        let clock = crate::clock::SystemClock;
        let mut paused = BoundedSweep::new(
            Instant::now() - Duration::from_secs(1),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        assert!(resume_straggler_trash(&parent, &mut paused).unwrap());
        let payload = trash_path.join("payload");
        assert!(payload.join("first.bin").exists());
        assert!(payload.join("second.bin").exists());

        let hold = Tree::open(&payload).unwrap();
        assert!(hold.try_lock_exclusive().unwrap());
        let mut held = BoundedSweep::new(
            Instant::now() + Duration::from_secs(30),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        assert!(!resume_straggler_trash(&parent, &mut held).unwrap());
        assert!(held
            .report
            .kept
            .iter()
            .any(|item| item.path == trash_path && item.reason == "the straggler payload is held"));
        assert!(payload.join("first.bin").exists());
        drop(hold);

        let mut resumed = BoundedSweep::new(
            Instant::now() + Duration::from_secs(30),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        assert!(!resume_straggler_trash(&parent, &mut resumed).unwrap());
        assert!(!trash_path.exists());
        assert!(resumed.reclaimed_bytes() > 0);
    }

    #[test]
    fn creating_leftover_deletion_revalidates_the_folder_it_opened() {
        let temp = crate::testing::TempDir::new("maintain-creating-revalidate").unwrap();
        let parent = temp.path().join("area");
        fs::create_dir(&parent).unwrap();
        let candidate = parent.join(".barge-creating-0123456789abcdef");
        let proven = |folder: &Path| {
            fs::create_dir(folder).unwrap();
            write_marker(
                folder,
                &RootMarker {
                    schema: crate::root::ROOT_SCHEMA.to_string(),
                    area: "test/roots".to_string(),
                    id: "0123456789abcdef".to_string(),
                    label: "slot".to_string(),
                    created_unix_ms: 1,
                    expires_unix_ms: None,
                    folder: None,
                    extra: crate::Extra::new(),
                },
            )
            .unwrap();
            let metadata = fs::symlink_metadata(folder).unwrap();
            (metadata.dev(), metadata.ino())
        };
        let clock = crate::clock::SystemClock;
        let sweep = BoundedSweep::new(
            Instant::now() + Duration::from_secs(30),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );

        // The folder classified as a proven leftover is replaced wholesale
        // before deletion claims it: the opened replacement must be kept.
        let identity = proven(&candidate);
        fs::remove_dir_all(&candidate).unwrap();
        fs::create_dir(&candidate).unwrap();
        fs::write(candidate.join("mine.txt"), b"foreign").unwrap();
        let revalidate =
            |tree: &Tree, path: &Path| creating_revalidated(tree, path, "test/roots", identity);
        let outcome =
            delete_straggler(&candidate, &parent, None, &sweep, Some(&revalidate)).unwrap();
        assert!(
            matches!(outcome, DeleteOutcome::Kept(_)),
            "a replacement is never claimed: {outcome:?}"
        );
        assert_eq!(fs::read(candidate.join("mine.txt")).unwrap(), b"foreign");

        // The same folder, unreplaced, passes revalidation and is claimed.
        fs::remove_dir_all(&candidate).unwrap();
        let identity = proven(&candidate);
        let revalidate =
            |tree: &Tree, path: &Path| creating_revalidated(tree, path, "test/roots", identity);
        let outcome =
            delete_straggler(&candidate, &parent, None, &sweep, Some(&revalidate)).unwrap();
        assert!(
            matches!(outcome, DeleteOutcome::Deleted { .. }),
            "the classified folder itself is claimed: {outcome:?}"
        );
        assert!(!candidate.exists());
    }

    /// A proven creating leftover at `folder`, returning its identity.
    fn proven_creating_folder(folder: &Path) -> (u64, u64) {
        fs::create_dir(folder).unwrap();
        write_marker(
            folder,
            &RootMarker {
                schema: crate::root::ROOT_SCHEMA.to_string(),
                area: "test/roots".to_string(),
                id: "0123456789abcdef".to_string(),
                label: "slot".to_string(),
                created_unix_ms: 1,
                expires_unix_ms: None,
                folder: None,
                extra: crate::Extra::new(),
            },
        )
        .unwrap();
        let metadata = fs::symlink_metadata(folder).unwrap();
        (metadata.dev(), metadata.ino())
    }

    #[test]
    fn creating_leftover_claim_rolls_back_a_replacement_swapped_after_revalidation() {
        let temp = crate::testing::TempDir::new("maintain-creating-claim-swap").unwrap();
        let parent = temp.path().join("area");
        fs::create_dir(&parent).unwrap();
        let candidate = parent.join(".barge-creating-0123456789abcdef");
        let identity = proven_creating_folder(&candidate);
        let clock = crate::clock::SystemClock;
        let sweep = BoundedSweep::new(
            Instant::now() + Duration::from_secs(30),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        // Swap the path wholesale after revalidation, in the last window
        // before the claim rename: the rename then moves the replacement,
        // the post-move identity check refuses it, and the rollback puts
        // it back where it was.
        let swap_path = candidate.clone();
        BEFORE_CLAIM_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::remove_dir_all(&swap_path).unwrap();
                fs::create_dir(&swap_path).unwrap();
                fs::write(swap_path.join("mine.txt"), b"foreign").unwrap();
            }));
        });
        let revalidate =
            |tree: &Tree, path: &Path| creating_revalidated(tree, path, "test/roots", identity);
        let outcome =
            delete_straggler(&candidate, &parent, None, &sweep, Some(&revalidate)).unwrap();
        assert!(
            matches!(outcome, DeleteOutcome::Kept(_)),
            "a post-revalidation replacement is never claimed: {outcome:?}"
        );
        assert_eq!(fs::read(candidate.join("mine.txt")).unwrap(), b"foreign");
        let trash = parent.join(TRASH_DIR);
        let wrappers_left = fs::read_dir(&trash)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        assert!(!wrappers_left, "the claim wrapper was rolled back");
    }

    #[test]
    fn resumed_straggler_claim_refuses_a_payload_replaced_after_claim() {
        let temp = crate::testing::TempDir::new("maintain-resume-payload-swap").unwrap();
        let parent = temp.path().join("area");
        fs::create_dir(&parent).unwrap();
        let source = parent.join("loose-old");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("data.bin"), b"payload").unwrap();
        let source_tree = Tree::open(&source).unwrap();
        let (wrapper_tree, _source_tree, trash_path) =
            move_test_straggler_to_trash(source_tree, &source, &parent.join(TRASH_DIR), 1_000)
                .unwrap();
        drop(wrapper_tree);
        drop(_source_tree);

        // Replace the claimed payload wholesale, as a crash-window swap
        // would leave it: resume must refuse its recorded identity.
        let payload = trash_path.join("payload");
        fs::rename(&payload, trash_path.join("old-payload")).unwrap();
        fs::create_dir(&payload).unwrap();
        fs::write(payload.join("mine.txt"), b"foreign").unwrap();

        let clock = crate::clock::SystemClock;
        let mut sweep = BoundedSweep::new(
            Instant::now() + Duration::from_secs(30),
            &clock,
            Arc::new(WatchdogProgress::default()),
        );
        assert!(!resume_straggler_trash(&parent, &mut sweep).unwrap());
        assert!(sweep.report.kept.iter().any(|item| {
            item.path == trash_path
                && item.reason == "the straggler payload changed after it was claimed or its identity is unavailable"
        }));
        assert_eq!(fs::read(payload.join("mine.txt")).unwrap(), b"foreign");
    }

    #[test]
    fn resumed_claim_requires_creation_time_even_when_inode_matches() {
        for legacy in [false, true] {
            let temp = crate::testing::TempDir::new("maintain-resume-identity").unwrap();
            let parent = temp.path().join("area");
            fs::create_dir(&parent).unwrap();
            let source = parent.join("old");
            fs::create_dir(&source).unwrap();
            let (wrapper, source_tree, path) = move_test_straggler_to_trash(
                Tree::open(&source).unwrap(),
                &source,
                &parent.join(TRASH_DIR),
                1_000,
            )
            .unwrap();
            drop(wrapper);
            drop(source_tree);
            let payload = path.join("payload");
            fs::rename(&payload, path.join("old")).unwrap();
            fs::create_dir(&payload).unwrap();
            fs::write(payload.join("foreign"), b"keep").unwrap();
            let MarkerRead::Valid(mut marker) = read_marker(&path) else {
                panic!("claim marker missing")
            };
            let replacement = fs::metadata(&payload).unwrap();
            marker
                .extra
                .insert("payload_dev".into(), replacement.dev().into());
            marker
                .extra
                .insert("payload_ino".into(), replacement.ino().into());
            if legacy {
                marker.extra.remove("payload_created_s");
                marker.extra.remove("payload_created_ns");
            } else {
                let created = payload_identity(&replacement).unwrap();
                marker.extra.insert(
                    "payload_created_ns".into(),
                    ((created.3 + 1) % 1_000_000_000).into(),
                );
            }
            write_marker(&path, &marker).unwrap();
            let clock = crate::clock::SystemClock;
            let mut sweep = BoundedSweep::new(
                Instant::now() + Duration::from_secs(30),
                &clock,
                Arc::new(WatchdogProgress::default()),
            );
            assert!(!resume_straggler_trash(&parent, &mut sweep).unwrap());
            assert!(sweep.report.kept.iter().any(|item| item.path == path));
            assert_eq!(fs::read(payload.join("foreign")).unwrap(), b"keep");
        }
    }

    #[test]
    fn live_state_rename_after_watchdog_expiry_does_not_overwrite_incomplete_run() {
        let temp = crate::testing::TempDir::new("maintain-watchdog-live-race").unwrap();
        let mount = temp.folder("stash").unwrap();
        let state = temp.folder("state").unwrap();

        let os = Arc::new(crate::os::FakeOs::with_volume(
            &mount,
            "DEADBEEF-1111-2222-3333-111111111111",
            20 << 30,
        ));
        let clock = Arc::new(crate::ManualClock::new(1_000_000));
        let barge = Barge::open_with(&state, os, clock).unwrap();
        barge
            .register_volume(crate::VolumeRegistration::new("Stash", &mount))
            .unwrap();

        // Pause the main pass immediately before renaming the live marker so the
        // watchdog fires and records its incomplete run first.
        let state_file = state.join("maintain.json");
        crate::state::set_before_rename(Some(Box::new(move || {
            let started = Instant::now();
            loop {
                let body = fs::read_to_string(&state_file).unwrap_or_default();
                if body.contains("\"budget_exceeded\": true") {
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "watchdog did not record before live rename resumed"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        })));

        // Install a pass probe too so we verify early budget exit clears it.
        crate::testing::set_maintain_probe(Some(Box::new(|| {
            panic!("pass probe should not run after watchdog already fired");
        })));

        let err = barge
            .maintain(
                MaintainOptions::new()
                    .budget(Duration::from_millis(20))
                    .watchdog_grace(Duration::from_millis(20))
                    .watchdog_exit(false),
            )
            .unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::Refused);
        assert!(err.to_string().contains("time budget"), "{err}");

        let recorded = barge.last_maintain().unwrap().unwrap();
        assert!(!recorded.complete);
        assert!(recorded.budget_exceeded);
        assert!(barge
            .maintain_state()
            .unwrap()
            .unwrap()
            .running_since_unix_ms
            .is_none());
        assert!(!barge.maintain_locked().unwrap());

        // Subsequent maintain runs cleanly with no leftover probe or lock.
        let report = barge.maintain(MaintainOptions::new()).unwrap();
        assert!(report.complete);
    }

    #[test]
    fn watchdog_gate_publishes_fired_record_even_after_finished_is_marked() {
        let temp = crate::testing::TempDir::new("watchdog-gate-finished").unwrap();
        let dest = temp.child("maintain.json");
        let watchdog_tmp = temp.child("watchdog.tmp");
        let late_tmp = temp.child("late.tmp");
        fs::write(&dest, b"complete").unwrap();
        fs::write(&watchdog_tmp, b"budget_exceeded").unwrap();
        fs::write(&late_tmp, b"should_not_overwrite").unwrap();

        let gate = WatchdogGate::default();
        gate.mark_finished();

        assert!(gate.publish_from_watchdog(&watchdog_tmp, &dest).unwrap());
        assert!(gate.is_expired());
        assert_eq!(fs::read(&dest).unwrap(), b"budget_exceeded");
        assert!(!gate.publish_if_live(&late_tmp, &dest).unwrap());
        assert_eq!(fs::read(&dest).unwrap(), b"budget_exceeded");
    }
}
