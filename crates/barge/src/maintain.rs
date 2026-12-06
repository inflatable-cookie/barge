//! Scheduled and on-demand housekeeping: expired idle scratch and leftover area trash.
//!
//! One bounded, idempotent pass over every registered volume sweeps expired idle
//! scratch roots (including on an attached RAM volume without mounting an absent
//! one) and reaps leftover entries in area `.trash/` folders at low I/O priority.
//! Holds, pins and ownership markers are respected identically to `sweep` and
//! `evict`. When the time bound expires, the pass records a cursor in
//! `maintain.json` and resumes from there on the next run.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::area::Area;
use crate::error::{Error, Result};
use crate::hold::Mode;
use crate::space::{SkippedRoot, SweptRoot};
use crate::trash::{dry_run_trash, sweep_trash_bounded, BoundedSweep};
use crate::volume::VolumeState;
use crate::{Barge, Core, Extra};

/// Schema name of the Barge-only maintenance state file (`maintain.json`).
pub const MAINTAIN_STATE_SCHEMA: &str = "barge.maintain-state/1";

/// Default time bound for one maintenance pass.
pub const DEFAULT_MAINTAIN_BUDGET: Duration = Duration::from_secs(300);

/// Options controlling one [`Barge::maintain`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintainOptions {
    /// Preview what would be reclaimed without deleting anything or recording a run.
    pub dry_run: bool,
    /// Maximum time the pass spends before pausing for the next run to resume.
    pub budget: Duration,
}

impl Default for MaintainOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            budget: DEFAULT_MAINTAIN_BUDGET,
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
}

/// Phase within one area where a bounded pass may pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintainPhase {
    Trash,
    Scratch,
    Done,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    pub deleted: Vec<SweptRoot>,
    pub kept: Vec<SkippedRoot>,
}

impl Barge {
    /// Run one bounded, idempotent housekeeping pass over every registered volume.
    ///
    /// Sweeps expired idle scratch roots (including on an attached RAM volume)
    /// and reaps leftover entries in area `.trash/` folders, respecting holds and
    /// pins. Unless `options.dry_run` is true, runs at low I/O priority and
    /// records the result in `maintain.json`.
    pub fn maintain(&self, options: MaintainOptions) -> Result<MaintainReport> {
        maintain(&self.core, options)
    }

    /// Read the most recent recorded maintenance run without writing state.
    pub fn last_maintain(&self) -> Result<Option<MaintainRun>> {
        Ok(self
            .core
            .state
            .read_maintain_state()?
            .and_then(|state| state.last_run))
    }
}

pub(crate) fn maintain(core: &Core, options: MaintainOptions) -> Result<MaintainReport> {
    if options.budget.is_zero() {
        return Err(Error::usage("maintain budget must be positive"));
    }
    if !options.dry_run {
        core.ensure_writable()?;
    }
    let _lock = if options.dry_run {
        None
    } else {
        Some(
            core.state
                .try_maintain_lock()?
                .ok_or_else(|| Error::refused("maintenance is already running"))?,
        )
    };
    let _io_guard = (!options.dry_run).then(crate::os::low_io_priority);

    let (resume_cursor, state_extra) = match core.state.read_maintain_state()? {
        Some(state) => (state.cursor, state.extra),
        None => (None, Extra::new()),
    };
    let resumed = resume_cursor.is_some();
    let started_unix_ms = core.clock.now_unix_ms();
    let deadline = core
        .clock
        .now_monotonic()
        .checked_add(options.budget)
        .unwrap_or_else(|| core.clock.now_monotonic() + Duration::from_secs(3600));

    let mut sweep = BoundedSweep::new(deadline, &*core.clock);
    let result = run_pass(core, options.dry_run, resume_cursor.as_ref(), &mut sweep);
    let finished_unix_ms = core.clock.now_unix_ms();
    let reclaimed_bytes = sweep.report.deleted_bytes();
    let reclaimed_entries = sweep.report.deleted.len();
    let kept_entries = sweep.report.kept.len();

    let persist =
        |complete: bool, error: Option<String>, cursor: Option<MaintainCursor>| MaintainState {
            schema: MAINTAIN_STATE_SCHEMA.to_string(),
            last_run: Some(MaintainRun {
                started_unix_ms,
                finished_unix_ms,
                reclaimed_bytes,
                reclaimed_entries,
                kept_entries,
                complete,
                error,
                extra: Extra::new(),
            }),
            cursor,
            extra: state_extra,
        };

    match result {
        Ok((next_cursor, None)) => {
            let complete = next_cursor.is_none();
            if !options.dry_run {
                core.state
                    .write_maintain_state(&persist(complete, None, next_cursor))?;
            }
            Ok(MaintainReport {
                dry_run: options.dry_run,
                started_unix_ms,
                finished_unix_ms,
                reclaimed_bytes,
                reclaimed_entries,
                kept_entries,
                complete,
                resumed,
                deleted: sweep.report.deleted,
                kept: sweep.report.kept,
            })
        }
        Ok((next_cursor, Some(error))) => {
            if !options.dry_run {
                let _ = core.state.write_maintain_state(&persist(
                    false,
                    Some(error.to_string()),
                    next_cursor,
                ));
            }
            Err(error)
        }
        Err(error) => {
            if !options.dry_run {
                let _ = core.state.write_maintain_state(&persist(
                    false,
                    Some(error.to_string()),
                    resume_cursor,
                ));
            }
            Err(error)
        }
    }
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
    sweep: &mut BoundedSweep<'_>,
) -> Result<(Option<MaintainCursor>, Option<Error>)> {
    let volumes = core.state.read_volumes()?;
    let mut area_records = core.state.read_areas()?;
    area_records.sort_by(|left, right| {
        (left.namespace.as_str(), left.name.as_str())
            .cmp(&(right.namespace.as_str(), right.name.as_str()))
    });

    let barge = Barge { core: core.clone() };
    let cursor_area_parts = cursor.map(|c| {
        (
            c.volume.as_str(),
            c.area.split_once('/').unwrap_or((c.area.as_str(), "")),
        )
    });
    let mut first_error = None;

    for spec in &volumes {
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

        for record in matching_areas {
            if cursor_area_parts.is_some_and(|(vol, ns_name)| {
                vol == spec.name && (record.namespace.as_str(), record.name.as_str()) < ns_name
            }) {
                continue;
            }
            let area = match barge.area_from_record(record.clone()) {
                Ok(area) => area,
                Err(error) => {
                    record_error(&mut first_error, error);
                    continue;
                }
            };
            let area_label = area.key().label();
            let area_cursor = cursor.filter(|c| c.volume == spec.name && c.area == area_label);
            if area_cursor.is_some_and(|c| c.phase == MaintainPhase::Done) {
                continue;
            }
            if sweep.expired() {
                return Ok((
                    Some(MaintainCursor {
                        volume: spec.name.clone(),
                        area: area_label,
                        phase: MaintainPhase::Trash,
                        dir_index: None,
                        entry: None,
                    }),
                    first_error,
                ));
            }

            if let Some(paused) =
                maintain_area(&area, dry_run, area_cursor, sweep, &mut first_error)
            {
                return Ok((Some(paused), first_error));
            }
        }
    }
    Ok((None, first_error))
}

fn maintain_area(
    area: &Area,
    dry_run: bool,
    area_cursor: Option<&MaintainCursor>,
    sweep: &mut BoundedSweep<'_>,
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
                        dry_run_trash(area, &directory, after_entry, sweep, &mut last_entry)
                    } else {
                        sweep_trash_bounded(area, &directory, after_entry, sweep, &mut last_entry)
                    };
                    match res {
                        Ok(true) => {
                            return Some(MaintainCursor {
                                volume: volume_name,
                                area: area_label,
                                phase: MaintainPhase::Trash,
                                dir_index: Some(dir_index),
                                entry: last_entry.or_else(|| after_entry.map(str::to_string)),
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

    if crate::scratch::is_scratch(area) {
        let after_entry = area_cursor
            .filter(|c| c.phase == MaintainPhase::Scratch)
            .and_then(|c| c.entry.as_deref());
        let mut last_entry = None;
        match sweep_scratch_bounded(area, dry_run, after_entry, sweep, &mut last_entry) {
            Ok(true) => {
                return Some(MaintainCursor {
                    volume: volume_name,
                    area: area_label,
                    phase: MaintainPhase::Scratch,
                    dir_index: None,
                    entry: last_entry.or_else(|| after_entry.map(str::to_string)),
                });
            }
            Ok(false) => {}
            Err(error) => record_error(first_error, error),
        }
    }

    None
}

fn sweep_scratch_bounded(
    area: &Area,
    dry_run: bool,
    after_entry: Option<&str>,
    sweep: &mut BoundedSweep<'_>,
    last_entry: &mut Option<String>,
) -> Result<bool> {
    let now = sweep.clock.now_unix_ms();
    for info in area.list_without_bytes()?.roots {
        if info.expires_unix_ms.is_none_or(|expires| expires > now) {
            continue;
        }
        let cursor_key = format!("{:020}:{}", info.created_unix_ms, info.id);
        if after_entry.is_some_and(|cursor| cursor_key.as_str() <= cursor) {
            continue;
        }
        if sweep.expired() {
            return Ok(true);
        }
        area.evict_expired_root(info, dry_run, &mut sweep.report)?;
        sweep.did_work = true;
        *last_entry = Some(cursor_key);
    }
    Ok(false)
}
