//! Walking a tree without following a symlink: removal and measurement.
//!
//! Every step is descriptor-relative: the folder is opened with `O_NOFOLLOW`,
//! each entry is classified with `fstatat(.., AT_SYMLINK_NOFOLLOW)`, each child
//! folder is opened from its parent's descriptor, and both the folder's
//! ownership and the filesystem it lives on are read from the descriptor that
//! was opened — never from a path or an entry seen a moment earlier. A process
//! racing inside the tree therefore cannot swap a folder for a symlink, or a
//! mount for a plain folder, between a check and the step that acts on it.
//!
//! A root's marker is removed last, after every other entry and only once
//! nothing else is left, so a walk that stops before that leaves a folder that is
//! still owned trash the next pass can finish. The marker has to go before the
//! folder can be removed, so a walk stopped at that last step leaves an empty
//! folder with no marker: [`Tree::remove_if_empty`] reaps exactly that residue,
//! and never a folder holding an entry — a writer that refills it leaves
//! markerless trash, which the sweep refuses and reports.

#![allow(unsafe_code)]

mod repair;

use repair::Recovery;

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::clock::Clock;
use crate::error::{Error, Result};
use crate::hold::Mode;
use crate::root::MARKER_NAME;

use super::open_directory;

/// The deepest tree a walk descends before it gives up on an entry. Measuring a
/// root and deleting it use the same cap, so a size never counts a tree the
/// deletion would refuse to reach.
pub const MAX_DEPTH: usize = 128;

/// What one no-follow tree removal did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Removed {
    /// The bytes of the regular files it removed.
    pub bytes: u64,
    /// Entries left in place: another filesystem, a tree that is too deep, or a
    /// folder whose path stopped naming it.
    pub skipped: Vec<PathBuf>,
    /// True when the folder this walk was opened on was removed.
    pub removed: bool,
    /// True when a bounded walk stopped at its deadline and can resume later.
    pub paused: bool,
}

/// A measured tree size, and whether the walk saw all of it.
///
/// Produced by [`crate::root::tree_bytes`], which documents what is counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeSize {
    pub bytes: u64,
    /// True when part of the tree was not counted, so `bytes` is a lower bound.
    pub approximate: bool,
}

/// Outcome of a bounded straggler inspection walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StragglerWalkOutcome {
    Complete,
    /// A recent mtime was found in the bounded sample.
    FreshSample,
    /// The sample reached its entry limit without finding a recent mtime.
    IdleSample,
    Symlink,
    NotFileOrDir,
    Gone,
    Incomplete(String),
}

/// Result of inspecting one straggler candidate without following symlinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StragglerWalk {
    pub bytes: u64,
    pub newest_mtime_ms: u64,
    pub sampled: bool,
    pub outcome: StragglerWalkOutcome,
}

/// What reaping an unmarked, possibly empty folder did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reaped {
    /// The folder is gone: this call removed it, or another sweep already did.
    Removed,
    /// The path no longer names the folder that was opened.
    Replaced,
    /// The folder holds an entry, so it is not the residue a deletion leaves.
    HoldsEntry,
}

/// A folder opened once, so its ownership, its filesystem and its tree are the
/// same folder. Removal and measurement both walk from this descriptor.
#[derive(Debug)]
pub(crate) struct Tree {
    directory: File,
    path: PathBuf,
    /// Set by [`Tree::try_lock_exclusive`]: this descriptor holds this
    /// tree's exclusive deletion lock, so dropping the tree must unlock
    /// explicitly (see the `Drop` impl).
    locked: AtomicBool,
}

impl Tree {
    /// Open a folder without following a symlink at it.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let directory =
            open_directory(path).map_err(|source| Error::io("cannot open", path, &source))?;
        Ok(Self {
            directory,
            path: path.to_path_buf(),
            locked: AtomicBool::new(false),
        })
    }

    /// The descriptor the marker is read through and the walk descends.
    pub(crate) fn directory(&self) -> &File {
        &self.directory
    }

    /// Take the exclusive deletion lock on this tree's descriptor without
    /// waiting, reporting whether it was free. Dropping the tree releases it
    /// explicitly (see the `Drop` impl), so the lock is held from here until
    /// the tree is consumed or dropped on every path — finished, paused,
    /// kept, or failed — and never longer.
    pub(crate) fn try_lock_exclusive(&self) -> Result<bool> {
        let locked = super::flock(&self.directory, Mode::Exclusive, false)?;
        if locked {
            self.locked.store(true, Ordering::Relaxed);
        }
        Ok(locked)
    }

    /// Whether the folder holds nothing but entries named in `allowed`, read
    /// through the descriptor it was opened on.
    pub(crate) fn holds_only(&self, allowed: &[&OsStr]) -> Result<bool> {
        let names = read_names(&self.directory)
            .map_err(|source| Error::io("cannot list", &self.path, &source))?;
        Ok(names.iter().all(|name| allowed.contains(&name.as_os_str())))
    }

    /// The path the folder was opened at, for the reports that name it.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Record the name a rename gave this folder, so the removal below removes
    /// it only while that name still means the folder this walk was opened on.
    pub(crate) fn rebased(mut self, path: PathBuf) -> Self {
        self.path = path;
        self
    }

    /// Reap this folder if it holds nothing, and only while the path still names
    /// the folder that was opened.
    ///
    /// `rmdir` is the emptiness test, so the decision and the removal are one
    /// atomic step: an entry a writer adds, before this call or between it and
    /// the removal, makes it refuse rather than be deleted.
    pub(crate) fn remove_if_empty(self) -> Result<Reaped> {
        if !names_opened(&self.directory, &self.path) {
            return Ok(Reaped::Replaced);
        }
        match std::fs::remove_dir(&self.path) {
            Ok(()) => Ok(Reaped::Removed),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(Reaped::Removed),
            // An entry is inside it, so it is not the empty residue a deletion
            // leaves: it is refused, never emptied.
            Err(source) if source.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                Ok(Reaped::HoldsEntry)
            }
            Err(source) => Err(Error::io("cannot remove", &self.path, &source)),
        }
    }

    /// Remove this folder and its tree, with the root marker last. An
    /// interruption before its last step leaves a folder that still carries the
    /// marker; stopped at its last step it leaves an empty folder, for the trash
    /// sweep to reap. Only trash deletion calls this: it may restore owner
    /// permissions on directories inside the owned trash tree.
    pub(crate) fn remove(self) -> Result<Removed> {
        remove_opened(self, &same_device, None)
    }

    /// Remove this folder until `deadline`, leaving the remaining tree for a
    /// later pass when the bound is reached.
    pub(crate) fn remove_until(self, deadline: Instant, clock: &dyn Clock) -> Result<Removed> {
        remove_opened(self, &same_device, Some((clock, deadline)))
    }

    /// The testable core of [`Tree::remove`].
    #[cfg(test)]
    pub(crate) fn remove_with(self, device: DeviceFn<'_>) -> Result<Removed> {
        remove_opened(self, device, None)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.locked.load(Ordering::Relaxed) {
            // Deletion guards are released by closing this descriptor, but
            // closing alone keeps the flock while a child another thread
            // forked still has its copy open before exec — so a sweep that
            // paused or finished would read as still deleting until that
            // child execs. Unlock the shared description explicitly at the
            // same moment the descriptor closes: the guard above holds the
            // lock until here on every path, and no longer.
            let _ = super::unlock_file(&self.directory);
        }
    }
}

/// The testable core: `device` answers which filesystem a folder is on, so a
/// test can claim a nested folder is another mount. It is asked with the path
/// and the device of the descriptor that was opened.
type DeviceFn<'a> = &'a dyn Fn(&Path, u64) -> u64;

struct Walk<'a> {
    root_device: u64,
    device: DeviceFn<'a>,
    recovery: Recovery,
    deadline: Option<(&'a dyn Clock, Instant)>,
}

impl Walk<'_> {
    fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|(clock, deadline)| clock.now_monotonic() >= deadline)
    }
}

fn same_device(_path: &Path, device: u64) -> u64 {
    device
}

/// Remove a tree without following a symlink and without crossing into another
/// filesystem.
#[cfg(test)]
pub(crate) fn remove_tree_with(path: &Path, device: DeviceFn<'_>) -> Result<Removed> {
    Tree::open(path)?.remove_with(device)
}

fn remove_opened(
    tree: Tree,
    device: DeviceFn<'_>,
    deadline: Option<(&dyn Clock, Instant)>,
) -> Result<Removed> {
    // The tree stays whole for the walk so its `Drop` releases any deletion
    // guard exactly when this walk ends, on every return path below.
    let directory = &tree.directory;
    let path = &tree.path;
    let root_device =
        device_of(directory).map_err(|source| Error::io("cannot inspect", path, &source))?;
    let walk = Walk {
        root_device,
        device,
        recovery: Recovery,
        deadline,
    };
    let marker = OsStr::new(MARKER_NAME);
    let mut removed = Removed::default();
    // Every entry but the root's marker goes first: a nested mount, an over-deep
    // tree or a failed step then leaves the marker in place, so the folder is
    // still owned trash rather than a markerless straggler Barge refuses. The
    // marker goes last; only the empty folder is left after it.
    let entries = walk
        .recovery
        .read_names(directory, path)
        .map_err(|source| Error::io("cannot list", path, &source))?;
    if walk.expired() {
        removed.paused = true;
        return Ok(removed);
    }
    let mut empty = true;
    for name in entries.iter().filter(|name| name.as_os_str() != marker) {
        let child_empty = remove_child(directory, name, &path.join(name), &walk, 0, &mut removed)?;
        empty &= child_empty;
        if removed.paused {
            return Ok(removed);
        }
    }
    // Something stayed, so the marker must stay too: the folder is still owned
    // trash that the next pass can finish.
    if !empty {
        removed.skipped.push(path.clone());
        return Ok(removed);
    }
    // The folder holds nothing but its marker, and the marker has to go before
    // the folder can: what is left if this step stops is an empty folder, which
    // the trash sweep reaps.
    let marker_removed = remove_child(
        directory,
        marker,
        &path.join(marker),
        &walk,
        0,
        &mut removed,
    )?;
    if removed.paused {
        return Ok(removed);
    }
    if !marker_removed {
        removed.skipped.push(path.clone());
        return Ok(removed);
    }
    if walk.expired() {
        removed.paused = true;
        return Ok(removed);
    }
    // Remove the empty folder only while the path still names the folder this
    // walk was opened on, checked immediately before the removal.
    if !names_opened(directory, path) {
        removed.skipped.push(path.clone());
        return Ok(removed);
    }
    if walk.expired() {
        removed.paused = true;
        return Ok(removed);
    }
    std::fs::remove_dir(path).map_err(|source| Error::io("cannot remove", path, &source))?;
    removed.removed = true;
    Ok(removed)
}

/// Whether the path still names the folder this walk was opened on.
fn names_opened(directory: &File, path: &Path) -> bool {
    super::file_identity(directory)
        .ok()
        .zip(super::path_identity(path).ok().flatten())
        .is_some_and(|(opened, named)| opened == named)
}

fn remove_contents(
    directory: &File,
    path: &Path,
    walk: &Walk<'_>,
    depth: usize,
    removed: &mut Removed,
) -> Result<bool> {
    if depth >= MAX_DEPTH {
        removed.skipped.push(path.to_path_buf());
        return Ok(false);
    }
    let entries = walk
        .recovery
        .read_names(directory, path)
        .map_err(|source| Error::io("cannot list", path, &source))?;
    if walk.expired() {
        removed.paused = true;
        return Ok(false);
    }
    let mut empty = true;
    for name in entries {
        let child_empty = remove_child(directory, &name, &path.join(&name), walk, depth, removed)?;
        empty &= child_empty;
        if removed.paused {
            return Ok(false);
        }
    }
    Ok(empty)
}

fn remove_child(
    directory: &File,
    name: &OsStr,
    path: &Path,
    walk: &Walk<'_>,
    depth: usize,
    removed: &mut Removed,
) -> Result<bool> {
    if walk.expired() {
        removed.paused = true;
        return Ok(false);
    }
    let metadata = match stat_at(directory, name) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(source) => return Err(Error::io("cannot inspect", path, &source)),
    };
    let kind = metadata.st_mode & libc::S_IFMT;
    if kind != libc::S_IFDIR {
        if walk.expired() {
            removed.paused = true;
            return Ok(false);
        }
        walk.recovery
            .unlink(directory, name, 0, path)
            .map_err(|source| Error::io("cannot remove", path, &source))?;
        if kind != libc::S_IFLNK {
            removed.bytes = removed.bytes.saturating_add(allocated_bytes(&metadata));
        }
        return Ok(true);
    }
    if (walk.device)(path, metadata.st_dev as u64) != walk.root_device {
        removed.skipped.push(path.to_path_buf());
        return Ok(false);
    }
    let nested = match walk.recovery.open_child(directory, name, &metadata) {
        Ok(Some(nested)) => nested,
        Ok(None) => {
            removed.skipped.push(path.to_path_buf());
            return Ok(false);
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(source) => return Err(Error::io("cannot open", path, &source)),
    };
    // Decide from the opened descriptor, so a replacement mount is left alone.
    let nested_device =
        device_of(&nested).map_err(|source| Error::io("cannot inspect", path, &source))?;
    if (walk.device)(path, nested_device) != walk.root_device {
        removed.skipped.push(path.to_path_buf());
        return Ok(false);
    }
    if !remove_contents(&nested, path, walk, depth + 1, removed)? {
        return Ok(false);
    }
    // Remove this folder only while its name still identifies the opened one.
    let current = super::file_identity(&nested)
        .ok()
        .zip(super::path_identity(path).ok().flatten())
        .is_some_and(|(opened, named)| opened == named);
    if !current {
        removed.skipped.push(path.to_path_buf());
        return Ok(false);
    }
    if walk.expired() {
        removed.paused = true;
        return Ok(false);
    }
    walk.recovery
        .unlink(directory, name, libc::AT_REMOVEDIR, path)
        .map_err(|source| Error::io("cannot remove", path, &source))?;
    Ok(true)
}

/// Measure a tree without following a symlink, without crossing into another
/// filesystem and without descending past [`MAX_DEPTH`]. Anything the walk could
/// not see is reported as an approximate size rather than counted as nothing.
pub(crate) fn measure_tree(path: &Path) -> TreeSize {
    measure_opened(path, &same_device)
}

/// Inspect a loose-scratch straggler without following symlinks.
///
/// Trees that fit within `max_entries` get a complete walk. Larger trees use a
/// breadth-first sample of at most `max_entries` entries. A recent mtime ends
/// either walk early because it is sufficient evidence to keep the tree. Both
/// walks are bounded by [`MAX_DEPTH`] and `deadline`.
pub(crate) fn inspect_straggler(
    path: &Path,
    max_entries: usize,
    fresh_after_ms: u64,
    deadline: std::time::Instant,
    clock: &dyn crate::clock::Clock,
) -> StragglerWalk {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return StragglerWalk {
                bytes: 0,
                newest_mtime_ms: 0,
                sampled: false,
                outcome: StragglerWalkOutcome::Gone,
            }
        }
        Err(source) => {
            return StragglerWalk {
                bytes: 0,
                newest_mtime_ms: 0,
                sampled: false,
                outcome: StragglerWalkOutcome::Incomplete(format!("cannot inspect: {source}")),
            }
        }
    };
    if metadata.file_type().is_symlink() {
        return StragglerWalk {
            bytes: 0,
            newest_mtime_ms: 0,
            sampled: false,
            outcome: StragglerWalkOutcome::Symlink,
        };
    }
    if metadata.is_file() {
        return StragglerWalk {
            bytes: metadata.blocks().saturating_mul(512),
            newest_mtime_ms: metadata_mtime_ms(&metadata),
            sampled: false,
            outcome: StragglerWalkOutcome::Complete,
        };
    }
    if !metadata.is_dir() {
        return StragglerWalk {
            bytes: 0,
            newest_mtime_ms: 0,
            sampled: false,
            outcome: StragglerWalkOutcome::NotFileOrDir,
        };
    }
    let directory = match open_directory(path) {
        Ok(directory) => directory,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            return StragglerWalk {
                bytes: 0,
                newest_mtime_ms: 0,
                sampled: false,
                outcome: StragglerWalkOutcome::Gone,
            }
        }
        Err(source) => {
            return StragglerWalk {
                bytes: 0,
                newest_mtime_ms: 0,
                sampled: false,
                outcome: StragglerWalkOutcome::Incomplete(format!("cannot open: {source}")),
            }
        }
    };
    let root_meta = match directory.metadata() {
        Ok(meta) => meta,
        Err(source) => {
            return StragglerWalk {
                bytes: 0,
                newest_mtime_ms: 0,
                sampled: false,
                outcome: StragglerWalkOutcome::Incomplete(format!("cannot inspect: {source}")),
            }
        }
    };
    let mut state = StragglerWalkState {
        root_device: root_meta.dev(),
        visited: 0,
        deadline,
        clock,
        bytes: 0,
        newest_mtime_ms: metadata_mtime_ms(&root_meta),
        sampled: false,
    };
    if state.newest_mtime_ms > fresh_after_ms {
        return StragglerWalk {
            bytes: state.bytes,
            newest_mtime_ms: state.newest_mtime_ms,
            sampled: true,
            outcome: StragglerWalkOutcome::FreshSample,
        };
    }
    match walk_straggler_breadth_first(
        &directory,
        state.root_device,
        max_entries,
        fresh_after_ms,
        &mut state,
    ) {
        Ok(()) => StragglerWalk {
            bytes: state.bytes,
            newest_mtime_ms: state.newest_mtime_ms,
            sampled: state.sampled,
            outcome: StragglerWalkOutcome::Complete,
        },
        Err(WalkStop::Fresh) => StragglerWalk {
            bytes: state.bytes,
            newest_mtime_ms: state.newest_mtime_ms,
            sampled: true,
            outcome: StragglerWalkOutcome::FreshSample,
        },
        Err(WalkStop::Sampled) => StragglerWalk {
            bytes: state.bytes,
            newest_mtime_ms: state.newest_mtime_ms,
            sampled: true,
            outcome: StragglerWalkOutcome::IdleSample,
        },
        Err(WalkStop::Incomplete(reason)) => StragglerWalk {
            bytes: state.bytes,
            newest_mtime_ms: state.newest_mtime_ms,
            sampled: state.sampled,
            outcome: StragglerWalkOutcome::Incomplete(reason),
        },
    }
}

struct StragglerWalkState<'a> {
    root_device: u64,
    visited: usize,
    deadline: std::time::Instant,
    clock: &'a dyn crate::clock::Clock,
    bytes: u64,
    newest_mtime_ms: u64,
    sampled: bool,
}

enum WalkStop {
    Fresh,
    Sampled,
    Incomplete(String),
}

struct PendingDirectory {
    /// Entry names from the opened root to this folder, reopened only when the
    /// breadth-first walk reaches it so queued folders hold no descriptors.
    names: Vec<OsString>,
    /// Device and inode observed when it was queued, so a replacement at the
    /// same path is never walked as the folder it replaced.
    identity: (u64, u64),
    depth: usize,
}

fn walk_straggler_breadth_first(
    root: &File,
    root_device: u64,
    max_entries: usize,
    fresh_after_ms: u64,
    state: &mut StragglerWalkState<'_>,
) -> std::result::Result<(), WalkStop> {
    let root_meta = root.metadata().map_err(|source| {
        WalkStop::Incomplete(format!("cannot inspect the root folder: {source}"))
    })?;
    let mut directories = VecDeque::from([PendingDirectory {
        names: Vec::new(),
        identity: (root_meta.dev(), root_meta.ino()),
        depth: 0,
    }]);

    while let Some(pending) = directories.pop_front() {
        if pending.depth >= MAX_DEPTH {
            return Err(WalkStop::Incomplete(
                "straggler tree exceeds max depth".to_string(),
            ));
        }
        // Reopen the queued folder descriptor-relative from the opened root,
        // following no symlink and holding only the path crossed. Queued
        // folders keep names, never descriptors, so open handles stay bounded
        // by depth instead of growing with the tree's width.
        let reopened = match pending.names.split_first() {
            None => None,
            Some((first, rest)) => {
                let mut reopened = open_at(Some(root), first).map_err(|source| {
                    WalkStop::Incomplete(format!("cannot reopen nested folder: {source}"))
                })?;
                for name in rest {
                    reopened = open_at(Some(&reopened), name).map_err(|source| {
                        WalkStop::Incomplete(format!("cannot reopen nested folder: {source}"))
                    })?;
                }
                let metadata = reopened.metadata().map_err(|source| {
                    WalkStop::Incomplete(format!("cannot inspect nested folder: {source}"))
                })?;
                if metadata.dev() != root_device {
                    return Err(WalkStop::Incomplete(
                        "contains another filesystem".to_string(),
                    ));
                }
                if (metadata.dev(), metadata.ino()) != pending.identity {
                    return Err(WalkStop::Incomplete(
                        "nested folder was replaced while walking".to_string(),
                    ));
                }
                Some(reopened)
            }
        };
        let directory = reopened.as_ref().unwrap_or(root);
        let remaining = max_entries.saturating_sub(state.visited);
        let (mut entries, _) = read_names_limited(directory, remaining.saturating_add(1))
            .map_err(|source| WalkStop::Incomplete(format!("cannot list: {source}")))?;
        entries.sort();
        for name in entries {
            if state.visited >= max_entries {
                state.sampled = true;
                return Err(WalkStop::Sampled);
            }
            state.visited += 1;
            if state.visited.is_multiple_of(256) && state.clock.now_monotonic() >= state.deadline {
                return Err(WalkStop::Incomplete(
                    "straggler walk exceeded time budget".to_string(),
                ));
            }
            let metadata = match stat_at(directory, &name) {
                Ok(metadata) => metadata,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(WalkStop::Incomplete(format!(
                        "cannot inspect entry: {source}"
                    )));
                }
            };
            let kind = metadata.st_mode & libc::S_IFMT;
            if kind == libc::S_IFLNK {
                continue;
            }
            let entry_mtime = stat_mtime_ms(&metadata);
            state.newest_mtime_ms = state.newest_mtime_ms.max(entry_mtime);
            if entry_mtime > fresh_after_ms {
                return Err(WalkStop::Fresh);
            }
            if kind != libc::S_IFDIR {
                state.bytes = state.bytes.saturating_add(allocated_bytes(&metadata));
                continue;
            }
            if metadata.st_dev as u64 != root_device {
                return Err(WalkStop::Incomplete(
                    "contains another filesystem".to_string(),
                ));
            }
            let nested = match open_at(Some(directory), &name) {
                Ok(nested) => nested,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(WalkStop::Incomplete(format!(
                        "cannot open nested folder: {source}"
                    )));
                }
            };
            let nested_meta = nested.metadata().map_err(|source| {
                WalkStop::Incomplete(format!("cannot inspect nested folder: {source}"))
            })?;
            if nested_meta.dev() != root_device {
                return Err(WalkStop::Incomplete(
                    "contains another filesystem".to_string(),
                ));
            }
            let nested_mtime = metadata_mtime_ms(&nested_meta);
            state.newest_mtime_ms = state.newest_mtime_ms.max(nested_mtime);
            if nested_mtime > fresh_after_ms {
                return Err(WalkStop::Fresh);
            }
            let mut names = pending.names.clone();
            names.push(name);
            directories.push_back(PendingDirectory {
                names,
                identity: (nested_meta.dev(), nested_meta.ino()),
                depth: pending.depth + 1,
            });
        }
    }
    Ok(())
}

fn unix_ms_from_parts(secs: i64, nsec: i64) -> u64 {
    if secs < 0 {
        return 0;
    }
    let ms = (secs as u64).saturating_mul(1000);
    let extra = u64::try_from(nsec.max(0)).unwrap_or(0) / 1_000_000;
    ms.saturating_add(extra)
}

fn metadata_mtime_ms(metadata: &std::fs::Metadata) -> u64 {
    unix_ms_from_parts(metadata.mtime(), metadata.mtime_nsec())
}

fn stat_mtime_ms(status: &libc::stat) -> u64 {
    unix_ms_from_parts(status.st_mtime, status.st_mtime_nsec)
}

fn measure_opened(path: &Path, device: DeviceFn<'_>) -> TreeSize {
    let mut measured = TreeSize::default();
    let directory = match open_directory(path) {
        Ok(directory) => directory,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            measured.approximate = true;
            return measured;
        }
        Err(_) => {
            // Not a folder: a plain file is counted, anything else is unknown.
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if !metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    measured.bytes = metadata.blocks().saturating_mul(512);
                }
                _ => measured.approximate = true,
            }
            return measured;
        }
    };
    let root_device = match device_of(&directory) {
        Ok(device) => device,
        Err(_) => {
            measured.approximate = true;
            return measured;
        }
    };
    measure_contents(&directory, path, root_device, 0, device, &mut measured);
    measured
}

fn measure_contents(
    directory: &File,
    path: &Path,
    root_device: u64,
    depth: usize,
    device: DeviceFn<'_>,
    measured: &mut TreeSize,
) {
    if depth >= MAX_DEPTH {
        // Deeper than deletion goes, so the rest is neither counted nor claimed.
        measured.approximate = true;
        return;
    }
    let entries = match read_names(directory) {
        Ok(entries) => entries,
        Err(_) => {
            measured.approximate = true;
            return;
        }
    };
    for name in entries {
        let child = path.join(&name);
        let metadata = match stat_at(directory, &name) {
            Ok(metadata) => metadata,
            Err(_) => {
                measured.approximate = true;
                continue;
            }
        };
        let kind = metadata.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            // A symlink is never followed, so its target is not counted.
            continue;
        }
        if kind != libc::S_IFDIR {
            measured.bytes = measured.bytes.saturating_add(allocated_bytes(&metadata));
            continue;
        }
        let nested = match open_at(Some(directory), &name) {
            Ok(nested) => nested,
            Err(_) => {
                measured.approximate = true;
                continue;
            }
        };
        let nested_device = match device_of(&nested) {
            Ok(device) => device,
            Err(_) => {
                measured.approximate = true;
                continue;
            }
        };
        if device(&child, nested_device) != root_device {
            // Another filesystem's data is not Barge's to count.
            continue;
        }
        measure_contents(&nested, &child, root_device, depth + 1, device, measured);
    }
}

/// The bytes an entry occupies: its allocated 512-byte blocks, so a sparse or
/// copy-on-write cloned file is counted at what it costs, not at its apparent
/// length. `st_blocks` is always in 512-byte units, whatever the filesystem's
/// block size, so a VM disk image does not overstate a soft cap or freed bytes.
fn allocated_bytes(status: &libc::stat) -> u64 {
    u64::try_from(status.st_blocks)
        .unwrap_or(0)
        .saturating_mul(512)
}

fn device_of(directory: &File) -> std::io::Result<u64> {
    Ok(directory.metadata()?.dev())
}

/// The names in an open folder.
///
/// A null `readdir` is end-of-stream only when the thread's `errno` is clear;
/// anything else is a failed enumeration and is returned as an error, so a
/// removal fails loudly and a measurement marks the size approximate rather
/// than reporting a partial sum as exact.
fn read_names(directory: &File) -> std::io::Result<Vec<OsString>> {
    read_names_limited(directory, usize::MAX).map(|(names, _)| names)
}

/// Read up to `limit` names, reporting whether the directory had more.
fn read_names_limited(directory: &File, limit: usize) -> std::io::Result<(Vec<OsString>, bool)> {
    #[cfg(test)]
    if READ_HOOK
        .with(|hooks| hooks.borrow_mut().pop_front())
        .unwrap_or(false)
    {
        return Err(std::io::Error::from_raw_os_error(libc::EIO));
    }
    let stream = DirStream::new(directory)?;
    // Its descriptor shares an offset with the caller's.
    // SAFETY: stream owns a valid directory stream.
    unsafe { libc::rewinddir(stream.0) };
    let mut names = Vec::new();
    while let Some(name) = stream.next_name()? {
        if is_dot(&name) {
            continue;
        }
        names.push(name);
        if names.len() >= limit {
            return Ok((names, true));
        }
    }
    Ok((names, false))
}

fn is_dot(name: &OsStr) -> bool {
    name == "." || name == ".."
}

#[derive(Debug)]
struct DirStream(*mut libc::DIR);

impl DirStream {
    fn new(directory: &File) -> std::io::Result<Self> {
        let duplicate = directory.try_clone()?;
        use std::os::fd::IntoRawFd;
        let fd = duplicate.into_raw_fd();
        // SAFETY: fdopendir takes ownership of fd on success.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let source = std::io::Error::last_os_error();
            // SAFETY: fdopendir failed, so fd is still ours.
            unsafe { libc::close(fd) };
            return Err(source);
        }
        Ok(Self(stream))
    }

    fn next_name(&self) -> std::io::Result<Option<OsString>> {
        clear_errno();
        // SAFETY: the stream is owned here and no borrowed entry escapes.
        let entry = unsafe { libc::readdir(self.0) };
        if entry.is_null() {
            return match errno() {
                0 => Ok(None),
                code => Err(std::io::Error::from_raw_os_error(code)),
            };
        }
        // SAFETY: readdir returned a valid entry with a NUL-terminated name.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        Ok(Some(OsStr::from_bytes(name.to_bytes()).to_os_string()))
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the stream and its duplicate fd.
        unsafe { libc::closedir(self.0) };
    }
}

/// A kernel directory offset plus the names consumed from its read-ahead
/// buffer. Unlike a Darwin telldir token this can be used after reopening.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryPosition {
    offset: i64,
    read: u32,
}

#[derive(Debug)]
pub(crate) struct UsageDirectory {
    file: File,
    stream: Option<DirStream>,
    position: DirectoryPosition,
    read_ahead: i64,
}

impl UsageDirectory {
    pub(crate) fn open(parent: Option<&Self>, name: &OsStr) -> std::io::Result<Self> {
        Ok(Self {
            file: open_at(parent.map(|dir| &dir.file), name)?,
            stream: None,
            position: DirectoryPosition::default(),
            read_ahead: 0,
        })
    }

    pub(crate) fn start(
        &mut self,
        position: DirectoryPosition,
        expired: &impl Fn() -> bool,
    ) -> std::io::Result<bool> {
        self.read_ahead = directory_seek(&self.file, position.offset, libc::SEEK_SET)?;
        self.position.offset = self.read_ahead;
        self.stream = Some(DirStream::new(&self.file)?);
        for _ in 0..position.read {
            if expired() {
                return Ok(false);
            }
            if self.next_raw()?.is_none() {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(true)
    }

    pub(crate) fn position(&self) -> DirectoryPosition {
        self.position
    }

    pub(crate) fn next(&mut self) -> std::io::Result<Option<OsString>> {
        loop {
            let name = self.next_raw()?;
            if name.as_deref().is_none_or(|name| !is_dot(name)) {
                return Ok(name);
            }
        }
    }

    fn next_raw(&mut self) -> std::io::Result<Option<OsString>> {
        let stream = self
            .stream
            .as_ref()
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        let Some(name) = stream.next_name()? else {
            return Ok(None);
        };
        let current = directory_seek(&self.file, 0, libc::SEEK_CUR)?;
        if current != self.read_ahead {
            self.position = DirectoryPosition {
                offset: self.read_ahead,
                read: 0,
            };
            self.read_ahead = current;
        }
        self.position.read += 1;
        Ok(Some(name))
    }

    pub(crate) fn stat(&self, name: Option<&OsStr>) -> std::io::Result<UsageStat> {
        usage_stat(&self.file, name)
    }

    pub(crate) fn capacity(&self) -> std::io::Result<(u64, u64)> {
        // SAFETY: fstatvfs writes into this valid buffer while the fd stays open.
        let mut status: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: the fd and output buffer are valid.
        if unsafe { libc::fstatvfs(self.file.as_raw_fd(), &mut status) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let block_bytes = |blocks| {
            u64::try_from(u128::from(blocks) * u128::from(status.f_frsize)).unwrap_or(u64::MAX)
        };
        Ok((
            block_bytes(status.f_blocks.saturating_sub(status.f_bfree)),
            block_bytes(status.f_bavail),
        ))
    }
}

fn directory_seek(file: &File, offset: i64, whence: libc::c_int) -> std::io::Result<i64> {
    // SAFETY: lseek takes a valid descriptor and two integers.
    let position = unsafe { libc::lseek(file.as_raw_fd(), offset, whence) };
    if position == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(position)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct UsageStat {
    pub(crate) mount: u64,
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) bytes: u64,
    pub(crate) mtime: u64,
    pub(crate) changed: (i64, i64),
    pub(crate) directory: bool,
    pub(crate) symlink: bool,
    pub(crate) linked: bool,
}

#[cfg(target_os = "linux")]
fn usage_stat(directory: &File, name: Option<&OsStr>) -> std::io::Result<UsageStat> {
    let (name, flags) = match name {
        Some(name) => (
            c_name(name)?,
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
        ),
        None => (CString::default(), libc::AT_EMPTY_PATH),
    };
    let mask = libc::STATX_BASIC_STATS | libc::STATX_MNT_ID;
    // SAFETY: statx writes to an owned buffer with a valid descriptor and C string.
    let mut status: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers remain valid for the call.
    if unsafe {
        libc::statx(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags,
            mask,
            &mut status,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if status.stx_mask & mask != mask {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "storage usage requires statx metadata and mount IDs",
        ));
    }
    let kind = libc::mode_t::from(status.stx_mode) & libc::S_IFMT;
    Ok(UsageStat {
        // Bind mounts have distinct mount IDs, while a Btrfs subvolume reached
        // as a folder retains its mount ID even though its st_dev differs.
        mount: status.stx_mnt_id,
        device: (u64::from(status.stx_dev_major) << 32) | u64::from(status.stx_dev_minor),
        inode: status.stx_ino,
        bytes: status.stx_blocks.saturating_mul(512),
        mtime: unix_ms_from_parts(status.stx_mtime.tv_sec, i64::from(status.stx_mtime.tv_nsec)),
        changed: (status.stx_ctime.tv_sec, i64::from(status.stx_ctime.tv_nsec)),
        directory: kind == libc::S_IFDIR,
        symlink: kind == libc::S_IFLNK,
        linked: status.stx_nlink > 1,
    })
}

#[cfg(not(target_os = "linux"))]
fn usage_stat(directory: &File, name: Option<&OsStr>) -> std::io::Result<UsageStat> {
    let status = if let Some(name) = name {
        stat_at(directory, name)?
    } else {
        // SAFETY: fstat fills this owned buffer through a valid descriptor.
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor and output buffer are valid.
        if unsafe { libc::fstat(directory.as_raw_fd(), &mut status) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        status
    };
    let kind = status.st_mode & libc::S_IFMT;
    let device = status.st_dev as u64;
    Ok(UsageStat {
        mount: device,
        device,
        inode: status.st_ino,
        bytes: allocated_bytes(&status),
        mtime: stat_mtime_ms(&status),
        changed: (status.st_ctime, status.st_ctime_nsec),
        directory: kind == libc::S_IFDIR,
        symlink: kind == libc::S_IFLNK,
        linked: status.st_nlink > 1,
    })
}

/// Clear this thread's `errno`, so a `readdir` that returns null says whether it
/// failed. Platforms without a named cell keep the previous behaviour: a failed
/// enumeration is then caught by the removal that finds a folder still non-empty
/// and by nothing else.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn clear_errno() {
    // SAFETY: `errno_cell` returns a pointer to this thread's errno cell.
    unsafe { *errno_cell() = 0 };
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clear_errno() {}

/// This thread's `errno`, or zero on a platform that does not name it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn errno() -> libc::c_int {
    // SAFETY: `errno_cell` returns a pointer to this thread's errno cell.
    unsafe { *errno_cell() }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn errno() -> libc::c_int {
    0
}

#[cfg(target_os = "macos")]
fn errno_cell() -> *mut libc::c_int {
    // SAFETY: `__error` returns this thread's errno cell.
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
fn errno_cell() -> *mut libc::c_int {
    // SAFETY: `__errno_location` returns this thread's errno cell.
    unsafe { libc::__errno_location() }
}

/// Open one folder, without following a symlink at it.
fn open_at(directory: Option<&File>, name: &OsStr) -> std::io::Result<File> {
    let name = c_name(name)?;
    let parent = directory.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
    // SAFETY: `openat` takes a descriptor this process holds (or `AT_FDCWD`) and
    // a NUL-terminated name; a successful call returns a new descriptor.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a descriptor nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// One entry's status, without following a symlink.
fn stat_at(directory: &File, name: &OsStr) -> std::io::Result<libc::stat> {
    let name = c_name(name)?;
    // SAFETY: `fstatat` writes one `libc::stat` into the buffer we own and reads
    // a descriptor this process holds and a NUL-terminated name.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call as described above.
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            &mut status,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(status)
}

/// Remove one entry of an open folder. A symlink is removed, never followed.
fn unlink_at(directory: &File, name: &OsStr, flags: libc::c_int) -> std::io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: `unlinkat` takes a descriptor this process holds and a
    // NUL-terminated name; it removes the entry named.
    let result = unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), flags) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    Ok(())
}

fn c_name(name: &OsStr) -> std::io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))
}

#[cfg(test)]
thread_local! {
    /// A seam for the enumeration failures a temporary folder cannot produce:
    /// each entry says whether that enumeration fails.
    static READ_HOOK: std::cell::RefCell<std::collections::VecDeque<bool>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(test)]
fn push_read_failure(fail: bool) {
    READ_HOOK.with(|hooks| hooks.borrow_mut().push_back(fail));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::{RootMarker, ROOT_SCHEMA};
    use std::os::unix::fs::MetadataExt;

    /// The bytes a file is charged for, as the walk counts them.
    fn charged(path: &Path) -> u64 {
        std::fs::symlink_metadata(path).unwrap().blocks() * 512
    }

    fn marker(id: &str) -> RootMarker {
        RootMarker {
            schema: ROOT_SCHEMA.to_string(),
            area: "test/area".to_string(),
            id: id.to_string(),
            label: "slot".to_string(),
            created_unix_ms: 1,
            expires_unix_ms: None,
            folder: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn trash_removal_repairs_owned_directories_without_following_links() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let temp = crate::testing::TempDir::new("tree-permissions").unwrap();
        let root = temp.path().join("trash-entry");
        let outside = temp.path().join("outside");
        for name in ["parent/locked", "readonly", "unreadable"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("file"), b"data").unwrap();
        }
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(outside.as_path(), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        symlink(&outside, root.join("link")).unwrap();
        std::fs::set_permissions(
            root.join("readonly/file"),
            std::fs::Permissions::from_mode(0o444),
        )
        .unwrap();
        for (name, mode) in [
            ("parent/locked", 0),
            ("readonly", 0o555),
            ("unreadable", 0o300),
        ] {
            std::fs::set_permissions(root.join(name), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let result = Tree::open(&root).unwrap().remove();
        let outside_mode = std::fs::symlink_metadata(&outside).unwrap().mode() & 0o777;
        // Restore surviving fixtures even if removal failed, before asserting.
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["parent/locked", "readonly", "unreadable"] {
            let path = root.join(name);
            if path.exists() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        assert!(result.unwrap().removed);
        assert!(!root.exists());
        assert_eq!(outside_mode, 0);
    }

    #[test]
    fn removal_lists_a_tree_after_holds_only() {
        let temp = crate::testing::TempDir::new("tree-list-twice").unwrap();
        let root = temp.folder("root").unwrap();
        std::fs::write(root.join("file"), b"data").unwrap();
        let tree = Tree::open(&root).unwrap();
        assert!(tree.holds_only(&[OsStr::new("file")]).unwrap());
        assert!(tree.remove().unwrap().removed);
        assert!(!root.exists());
    }

    #[test]
    fn a_marker_named_file_below_the_root_is_removed_in_ordinary_order() {
        let temp = crate::testing::TempDir::new("tree-nested-marker").unwrap();
        let root = temp.path().join("slot-0123456789abcdef");
        std::fs::create_dir_all(root.join("build/deep")).unwrap();
        std::fs::create_dir_all(root.join("mount")).unwrap();
        crate::root::write_marker(&root, &marker("0123456789abcdef")).unwrap();
        // A consumer's own files that carry the marker's name are not the root's
        // marker: only the top-level entry is held back.
        std::fs::write(root.join("build").join(MARKER_NAME), b"not ours").unwrap();
        std::fs::write(root.join("build/deep").join(MARKER_NAME), b"nor this one").unwrap();

        // The seam reports a top-level folder as another filesystem, so the walk
        // stops with the root's marker in place and the rest of the tree walked.
        let removed = remove_tree_with(&root, &|path, device| {
            if path.ends_with("mount") {
                device + 1
            } else {
                device
            }
        })
        .unwrap();

        assert!(!removed.removed);
        assert!(
            root.join(MARKER_NAME).exists(),
            "the root's marker is held back"
        );
        assert!(
            !root.join("build").join(MARKER_NAME).exists(),
            "a deeper file of the same name goes in listing order"
        );
        assert!(!root.join("build/deep").join(MARKER_NAME).exists());
        assert!(!root.join("build").exists());
        assert!(root.join("mount").is_dir(), "the skipped folder stays");
    }

    #[test]
    fn a_nested_filesystem_is_skipped_by_the_opened_descriptor() {
        let temp = crate::testing::TempDir::new("tree-device").unwrap();
        let root = temp.path().join("slot-0123456789abcdef");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        crate::root::write_marker(&root, &marker("0123456789abcdef")).unwrap();
        std::fs::write(nested.join("keep.txt"), b"keep").unwrap();
        std::fs::write(root.join("counted.bin"), vec![b'x'; 8]).unwrap();
        let counted_bytes = charged(&root.join("counted.bin"));

        // The fixture cannot mount a second filesystem, so the seam reports one
        // for the folder a mount would appear as. The decision is taken on the
        // descriptor that was opened, so a swap between the entry and the open
        // cannot change it.
        let removed = remove_tree_with(&root, &|path, device| {
            if path.ends_with("nested") {
                device + 1
            } else {
                device
            }
        })
        .unwrap();

        assert!(
            nested.join("keep.txt").exists(),
            "the nested mount survives"
        );
        assert!(removed.skipped.contains(&nested));
        assert!(removed.skipped.contains(&root));
        assert!(!removed.removed);
        assert_eq!(
            removed.bytes, counted_bytes,
            "only the file that was removed is counted"
        );
        assert!(!root.join("counted.bin").exists());
        assert!(
            root.join(crate::root::MARKER_NAME).exists(),
            "the marker goes last, so a walk that stopped keeps it"
        );
    }

    #[test]
    fn an_opened_tree_keeps_the_folder_it_was_opened_on() {
        let temp = crate::testing::TempDir::new("tree-replaced").unwrap();
        let root = temp.path().join("slot-0123456789abcdef");
        std::fs::create_dir(&root).unwrap();
        crate::root::write_marker(&root, &marker("0123456789abcdef")).unwrap();
        std::fs::write(root.join("owned.bin"), b"owned").unwrap();

        let tree = Tree::open(&root).unwrap();
        // A replacement at the path after the open, as a racing writer does.
        let held = temp.path().join("held");
        std::fs::rename(&root, &held).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("replacement.bin"), b"keep me").unwrap();

        assert_eq!(tree.path(), root.as_path(), "the tree names what it opened");
        let removed = tree.remove().unwrap();

        assert!(removed.skipped.contains(&root), "the path changed under it");
        assert!(!removed.removed);
        assert!(
            root.join("replacement.bin").exists(),
            "the replacement was never walked"
        );
        assert!(!held.join("owned.bin").exists(), "the opened tree was");
        assert!(
            held.is_dir() && std::fs::read_dir(&held).unwrap().next().is_none(),
            "the folder that moved is left empty and is reaped by the trash sweep"
        );
    }

    /// Deny a folder's own removal, which is decided by the mode of its parent,
    /// while leaving its entries removable.
    fn deny_parent_writes(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    fn allow_writes(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_final_step_that_cannot_remove_the_folder_leaves_an_empty_folder() {
        if crate::os::running_as_root() {
            // Root ignores the mode that makes the last step fail.
            return;
        }
        let temp = crate::testing::TempDir::new("tree-final-failure").unwrap();
        let trash = temp.folder("trash").unwrap();
        let root = trash.join("slot-0123456789abcdef");
        std::fs::create_dir_all(root.join("build")).unwrap();
        crate::root::write_marker(&root, &marker("0123456789abcdef")).unwrap();
        std::fs::write(root.join("build/artifact.bin"), b"artifact").unwrap();
        // The walk can empty the folder, but its parent refuses the folder's own
        // removal, so it fails at its very last step.
        deny_parent_writes(&trash);

        let error = Tree::open(&root).unwrap().remove().unwrap_err();

        allow_writes(&trash);
        assert_eq!(error.kind(), crate::error::ErrorKind::Io, "{error}");
        assert!(!root.join("build").exists(), "the tree was walked");
        assert!(
            !root.join(crate::root::MARKER_NAME).exists(),
            "the marker went before the folder, so the last step leaves no marker"
        );
        assert!(
            std::fs::read_dir(&root).unwrap().next().is_none(),
            "and nothing else: the residue is only ever an empty folder"
        );

        // That residue is exactly what the trash sweep reaps.
        assert_eq!(
            Tree::open(&root).unwrap().remove_if_empty().unwrap(),
            Reaped::Removed
        );
        assert!(!root.exists());
    }

    #[test]
    fn an_empty_folder_is_reaped_but_a_filled_one_is_never_emptied() {
        let temp = crate::testing::TempDir::new("tree-reap").unwrap();
        let empty = temp.folder("empty-leftover").unwrap();
        assert_eq!(
            Tree::open(&empty).unwrap().remove_if_empty().unwrap(),
            Reaped::Removed
        );
        assert!(!empty.exists());

        let filled = temp.folder("filled-leftover").unwrap();
        std::fs::write(filled.join("keep.txt"), b"keep").unwrap();
        assert_eq!(
            Tree::open(&filled).unwrap().remove_if_empty().unwrap(),
            Reaped::HoldsEntry,
            "a folder holding an entry is not the residue"
        );
        assert!(filled.join("keep.txt").exists());
    }

    #[test]
    fn a_reaped_folder_is_the_one_that_was_opened() {
        let temp = crate::testing::TempDir::new("tree-reap-moved").unwrap();
        let path = temp.folder("leftover").unwrap();
        let tree = Tree::open(&path).unwrap();
        // A replacement at the path after the open, as a racing writer does.
        let held = temp.path().join("held");
        std::fs::rename(&path, &held).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("replacement.bin"), b"keep me").unwrap();

        assert_eq!(
            tree.remove_if_empty().unwrap(),
            Reaped::Replaced,
            "another folder is at the path now"
        );
        assert!(path.join("replacement.bin").exists());
        assert!(
            held.is_dir(),
            "the folder that moved was not removed by path"
        );
    }

    #[test]
    fn a_failed_enumeration_is_not_an_end_of_stream() {
        let temp = crate::testing::TempDir::new("tree-list").unwrap();
        let root = temp.path().join("slot-0123456789abcdef");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        crate::root::write_marker(&root, &marker("0123456789abcdef")).unwrap();
        std::fs::write(root.join("readable.bin"), vec![b'x'; 6]).unwrap();
        std::fs::write(root.join("nested/other.bin"), vec![b'x'; 32]).unwrap();
        let marker_bytes = charged(&root.join(crate::root::MARKER_NAME));
        let readable_bytes = charged(&root.join("readable.bin"));

        // The root lists, its child folder does not: the sum is a lower bound.
        push_read_failure(false);
        push_read_failure(true);
        let measured = measure_tree(&root);
        assert_eq!(
            measured.bytes,
            readable_bytes + marker_bytes,
            "what was listed is counted"
        );
        assert!(
            measured.approximate,
            "a failed enumeration is never called exact"
        );

        // The same failure makes a removal fail loudly instead of claiming a
        // folder it did not empty.
        push_read_failure(false);
        push_read_failure(true);
        let tree = Tree::open(&root).unwrap();
        let error = tree.remove().unwrap_err();
        assert_eq!(error.kind(), crate::error::ErrorKind::Io, "{error}");
        assert!(root.join("nested/other.bin").exists());
        assert!(
            root.join(crate::root::MARKER_NAME).exists(),
            "a walk that failed keeps the marker"
        );
    }

    #[test]
    fn the_walk_stops_at_the_depth_cap() {
        let temp = crate::testing::TempDir::new("tree-depth").unwrap();
        let root = temp.path().join("slot-0123456789abcdef");
        let mut deepest = root.clone();
        std::fs::create_dir_all(&root).unwrap();
        crate::root::write_marker(&root, &marker("0123456789abcdef")).unwrap();
        for _ in 0..MAX_DEPTH + 2 {
            deepest = deepest.join("n");
            std::fs::create_dir(&deepest).unwrap();
        }
        let removed = Tree::open(&root).unwrap().remove().unwrap();
        assert!(!removed.skipped.is_empty(), "the deep tree stays in place");
        assert!(!removed.removed);
        assert!(deepest.is_dir());
        assert!(
            root.join(crate::root::MARKER_NAME).exists(),
            "the folder past the cap keeps the marker that still owns it"
        );

        // Measuring stops at the same cap, so a size never counts a tree the
        // deletion would refuse to reach: only the marker above the cap, which
        // the walk kept, is charged.
        let measured = measure_tree(&root);
        assert!(measured.approximate, "an uncounted tree is never exact");
        assert_eq!(
            measured.bytes,
            charged(&root.join(crate::root::MARKER_NAME)),
            "the tree past the cap is past the cap for measuring too"
        );
    }
}
