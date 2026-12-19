//! Read-only usage accounting, advanced only by scheduled maintenance.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::io::{self, BufReader};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::os::tree::{DirectoryPosition, UsageDirectory, UsageStat, MAX_DEPTH};
use crate::{
    AreaRecord, Barge, Class, Core, Error, Layout, MaintainCancel, Mode, Result, Volume,
    VolumeSpec, VolumeState,
};

const CACHE_FILE: &str = "usage.json";
const WALK_FILE: &str = "usage-walk.json";
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10);
const HOUR_MS: u64 = 60 * 60 * 1_000;

/// A cached usage breakdown, stored as `barge.usage/1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageCache {
    schema: CacheSchema,
    pub volumes: Vec<VolumeUsage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum CacheSchema {
    #[serde(rename = "barge.usage/1")]
    V1,
}

impl UsageCache {
    /// Look up the same registered device and mount that were measured.
    pub fn volume(&self, spec: &VolumeSpec) -> Option<&VolumeUsage> {
        self.volumes.iter().find(|volume| volume.matches(spec))
    }
}

/// Capacity sampled at the start of a scan, with entries updated as they finish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeUsage {
    pub name: String,
    pub uuid: String,
    pub mount: PathBuf,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub measured_at: u64,
    /// Sorted by decreasing bytes, then path. Parent rows include their children.
    pub entries: Vec<UsageEntry>,
    pub progress: Option<UsageProgress>,
}

impl VolumeUsage {
    fn matches(&self, spec: &VolumeSpec) -> bool {
        self.name == spec.name && self.uuid == spec.uuid && self.mount == spec.mount
    }
}

/// The directory frontier of an unfinished scan. Entries beyond it can still be undiscovered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageProgress {
    /// Number of names examined in this volume scan, including skipped names.
    pub visited: u64,
    /// Mount-relative folders still open, from the root of the walk to its current directory.
    pub pending: Vec<String>,
}

/// One reported folder, measured with allocated blocks and Unix-millisecond timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageEntry {
    pub path: String,
    pub kind: UsageKind,
    pub bytes: u64,
    pub files: u64,
    pub newest_mtime: u64,
    pub measured_at: u64,
    pub complete: bool,
}

impl UsageEntry {
    /// Whether this observation is over 48 hours old.
    pub fn stale_at(&self, now: u64) -> bool {
        now.saturating_sub(self.measured_at) > 48 * HOUR_MS
    }

    /// Whether a completed entry has had no observed changes for over seven days.
    pub fn cleanup_candidate_at(&self, now: u64) -> bool {
        self.complete && now.saturating_sub(self.newest_mtime) > 7 * 24 * HOUR_MS
    }
}

/// The registry relationship of a reported folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageKind {
    BargeClass,
    BargeArea,
    Unmanaged,
}

impl Barge {
    /// Read the usage cache from account state. An absent cache is normal before
    /// the first measurement. An unreadable or unsupported cache is reported.
    /// This call takes no lock and never inspects a registered drive.
    pub fn usage(&self) -> Result<Option<UsageCache>> {
        read(&self.state_dir().join(CACHE_FILE))
    }
}

// Only maintenance loads the cursor and hard-link identities. The public cache
// stays small even when an interrupted scan has seen many hard links.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    scans: Vec<Scan>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scan {
    last_attempt: Option<u64>,
    volume: VolumeUsage,
    walk: Option<Walk>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Walk {
    stack: Vec<Frame>,
    visited: u64,
    links: HashSet<(u64, u64)>,
    seen: BTreeSet<String>,
    uncertain: BTreeSet<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    name: OsString,
    kind: Option<UsageKind>,
    inode: (u64, u64),
    changed: (i64, i64),
    position: DirectoryPosition,
    totals: Totals,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Totals {
    bytes: u64,
    files: u64,
    newest_mtime: u64,
    partial: bool,
}

impl Totals {
    fn from_stat(stat: UsageStat) -> Self {
        Self {
            bytes: stat.bytes,
            files: u64::from(!stat.directory),
            newest_mtime: stat.mtime,
            partial: false,
        }
    }

    fn add(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.files = self.files.saturating_add(other.files);
        self.newest_mtime = self.newest_mtime.max(other.newest_mtime);
        self.partial |= other.partial;
    }

    fn entry(self, path: String, kind: UsageKind, measured_at: u64) -> UsageEntry {
        UsageEntry {
            path,
            kind,
            bytes: self.bytes,
            files: self.files,
            newest_mtime: self.newest_mtime,
            measured_at,
            complete: !self.partial,
        }
    }
}

impl Frame {
    fn new(name: OsString, kind: Option<UsageKind>, stat: UsageStat) -> Self {
        Self {
            name,
            kind,
            inode: (stat.device, stat.inode),
            changed: stat.changed,
            position: DirectoryPosition::default(),
            totals: Totals::from_stat(stat),
        }
    }

    fn observe(&mut self, stat: UsageStat) {
        self.totals.newest_mtime = self.totals.newest_mtime.max(stat.mtime);
        self.totals.partial |= self.changed != stat.changed;
    }
}

struct Folders {
    classes: Vec<PathBuf>,
    areas: Vec<PathBuf>,
    #[cfg(test)]
    foreign_inode: Option<u64>,
}

impl Folders {
    fn registered(spec: &VolumeSpec, layout: &Layout, areas: &[AreaRecord]) -> Self {
        let base = Path::new(&spec.root_dir);
        let mut classes: Vec<_> = layout
            .classes
            .values()
            .filter(|placement| placement.volume == spec.name)
            .map(|placement| base.join(&placement.path))
            .collect();
        if spec.ram.is_some()
            && !layout
                .classes
                .get(&Class::Scratch)
                .is_some_and(|placement| {
                    placement.volume == spec.name && placement.path == crate::scratch::NAMESPACE
                })
        {
            classes.push(base.join(crate::scratch::NAMESPACE));
        }
        let areas = areas
            .iter()
            .filter(|area| area.volume == spec.name)
            .map(|area| base.join(area.effective_folder()))
            .collect();
        Self {
            classes,
            areas,
            #[cfg(test)]
            foreign_inode: None,
        }
    }

    fn contains(&self, mount: u64, stat: UsageStat) -> bool {
        #[cfg(test)]
        if Some(stat.inode) == self.foreign_inode {
            return false;
        }
        stat.mount == mount
    }

    fn kind(&self, path: &Path) -> Option<UsageKind> {
        let top = path.components().count() == 1;
        if self.classes.iter().any(|class| class == path) {
            Some(UsageKind::BargeClass)
        } else if self
            .classes
            .iter()
            .any(|class| path.parent() == Some(class.as_path()))
            || (top && self.areas.iter().any(|area| area.starts_with(path)))
        {
            Some(UsageKind::BargeArea)
        } else {
            top.then_some(UsageKind::Unmanaged)
        }
    }
}

/// Run usage after sweeping, within the remaining maintenance budget.
pub(crate) fn maintain_refresh(
    core: &Core,
    deadline: Instant,
    dry_run: bool,
    progress: &crate::trash::WatchdogProgress,
    cancel: Option<&MaintainCancel>,
) -> (Option<Result<()>>, Option<u64>, bool) {
    let started = core.clock.now_monotonic();
    let cancelled = cancel.is_some_and(MaintainCancel::is_cancelled);
    let skipped = !dry_run && (cancelled || started >= deadline);
    if dry_run || skipped {
        if skipped {
            progress.skip_usage();
        }
        return (None, None, skipped);
    }
    progress.begin_usage();
    #[cfg(any(test, feature = "testing"))]
    if let Some(probe) = crate::testing::take_maintain_usage_probe() {
        probe();
    }
    let result = refresh(core, deadline, cancel);
    let elapsed = core
        .clock
        .now_monotonic()
        .saturating_duration_since(started);
    let duration = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    progress.finish_usage(duration);
    (Some(result), Some(duration), false)
}

/// Advance readable volumes in turn, publishing after each bounded segment.
/// Called only under the maintain lock, utility priority and watchdog.
pub(crate) fn refresh(
    core: &Core,
    deadline: Instant,
    cancel: Option<&MaintainCancel>,
) -> Result<()> {
    let expired = || {
        cancel.is_some_and(MaintainCancel::is_cancelled) || core.clock.now_monotonic() >= deadline
    };
    if expired() {
        return Ok(());
    }
    let root = core.state.root();
    let previous: Option<UsageCache> = read(&root.join(CACHE_FILE))?;
    let mut checkpoint: Checkpoint = read(&root.join(WALK_FILE))?.unwrap_or_else(|| Checkpoint {
        scans: previous
            .into_iter()
            .flat_map(|cache| cache.volumes)
            .map(|volume| Scan {
                last_attempt: Some(volume.measured_at),
                volume,
                walk: None,
            })
            .collect(),
    });
    let layout = core.account_layout()?;
    let areas = core.state.read_areas()?;
    let specs = core.state.read_volumes()?;
    checkpoint
        .scans
        .retain(|scan| specs.iter().any(|spec| scan.volume.matches(spec)));
    let mut present = Vec::new();
    let mut first_error = None;
    for spec in specs {
        if expired() {
            return Ok(());
        }
        let volume = Volume::new(core.clone(), spec);
        match volume.state() {
            Ok(VolumeState::Present) => present.push(volume),
            Ok(_) => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    present.sort_by_key(|volume| {
        checkpoint
            .scans
            .iter()
            .find(|scan| scan.volume.matches(volume.spec()))
            .and_then(|scan| scan.last_attempt)
    });
    let count = present.len();
    for (index, volume) in present.into_iter().enumerate() {
        let now = core.clock.now_monotonic();
        if expired() {
            break;
        }
        let share = u32::try_from(count - index).unwrap_or(u32::MAX);
        let volume_deadline = now + deadline.saturating_duration_since(now) / share;
        let folders = Folders::registered(volume.spec(), &layout, &areas);
        let slot = prepare_scan(&mut checkpoint, volume.spec());
        // Coordinate with RAM eject just as the sweeps do.
        let _ram_lock = if volume.spec().ram.is_some() {
            match volume.ram_lock(Mode::Shared) {
                Ok(lock) => lock,
                Err(error) => {
                    first_error.get_or_insert(error);
                    continue;
                }
            }
        } else {
            None
        };
        loop {
            let now = core.clock.now_monotonic();
            if expired() || now >= volume_deadline {
                break;
            }
            let segment = volume_deadline.min(now + CHECKPOINT_INTERVAL);
            let scan = &mut checkpoint.scans[slot];
            match advance(core, &volume, &folders, scan, || {
                expired() || core.clock.now_monotonic() >= segment
            }) {
                Ok(()) => {
                    let complete = scan.walk.is_none();
                    save(root, &checkpoint)?;
                    if complete {
                        break;
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                    break;
                }
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn prepare_scan(checkpoint: &mut Checkpoint, spec: &VolumeSpec) -> usize {
    if let Some(index) = checkpoint
        .scans
        .iter()
        .position(|scan| scan.volume.matches(spec))
    {
        return index;
    }
    checkpoint.scans.push(Scan {
        last_attempt: None,
        volume: VolumeUsage {
            name: spec.name.clone(),
            uuid: spec.uuid.clone(),
            mount: spec.mount.clone(),
            used_bytes: 0,
            free_bytes: 0,
            measured_at: 0,
            entries: Vec::new(),
            progress: None,
        },
        walk: None,
    });
    checkpoint.scans.len() - 1
}

fn open_mount(volume: &Volume) -> Result<(UsageDirectory, UsageStat)> {
    let mount = &volume.spec().mount;
    let open = || {
        UsageDirectory::open(None, mount.as_os_str())
            .map_err(|error| Error::io("cannot open usage mount", mount, &error))
    };
    let stat = |directory: &UsageDirectory| {
        directory
            .stat(None)
            .map_err(|error| Error::io("cannot inspect usage mount", mount, &error))
    };
    let directory = open()?;
    let root = stat(&directory)?;
    if volume.state()? == VolumeState::Present {
        let current = stat(&open()?)?;
        if (root.mount, root.device, root.inode) == (current.mount, current.device, current.inode) {
            return Ok((directory, root));
        }
    }
    Err(Error::refused(format!(
        "{} changed during usage measurement",
        volume.name()
    )))
}

fn advance(
    core: &Core,
    volume: &Volume,
    folders: &Folders,
    scan: &mut Scan,
    expired: impl Fn() -> bool,
) -> Result<()> {
    let (directory, root) = open_mount(volume)?;
    let now = core.clock.now_unix_ms();
    if scan
        .walk
        .as_ref()
        .and_then(|walk| walk.stack.first())
        .is_none_or(|frame| frame.inode != (root.device, root.inode))
    {
        let (used, free) = directory.capacity().map_err(|error| {
            Error::io(
                "cannot read usage capacity at",
                &volume.spec().mount,
                &error,
            )
        })?;
        scan.volume.used_bytes = used;
        scan.volume.free_bytes = free;
        scan.volume.measured_at = now;
        scan.walk = Some(Walk {
            stack: vec![Frame::new(OsString::new(), None, root)],
            ..Walk::default()
        });
    }
    scan.last_attempt = Some(now);
    let Some(walk) = &mut scan.walk else {
        return Ok(());
    };
    let mut readers = vec![directory];
    let mut path = PathBuf::new();
    // Reopen only the saved directory stack, never a path descended through
    // unverified parents. A replaced branch invalidates that part of the scan.
    for (index, frame) in walk.stack.iter_mut().enumerate() {
        if expired() {
            return Ok(());
        }
        let reader = if index == 0 {
            readers.last_mut()
        } else if Path::new(&frame.name)
            .components()
            .eq([Component::Normal(&frame.name)])
        {
            match open_child(readers.last(), &frame.name, root.mount, folders) {
                Ok(Some((directory, _))) => {
                    readers.push(directory);
                    readers.last_mut()
                }
                _ => None,
            }
        } else {
            return Err(Error::unknown_state(
                "usage cursor contains an invalid directory name",
            ));
        };
        let resumed = if let Some(reader) = reader {
            match reader.stat(None) {
                Ok(stat) if frame.inode == (stat.device, stat.inode) => {
                    frame.observe(stat);
                    match reader.start(frame.position, &expired) {
                        Ok(true) => Some(()),
                        Ok(false) => return Ok(()),
                        Err(_) => None,
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        if resumed.is_none() {
            // A changed or inaccessible frontier is a partial measurement.
            // Close the remaining frames through their normal accumulation path.
            let found = readers.len() > index;
            if found {
                readers.pop();
            }
            let mut failed_path = walk.path();
            while walk.stack.len() > index {
                close_frame(walk, &mut scan.volume, &failed_path, now, true);
                failed_path.pop();
            }
            break;
        }
        path.push(&frame.name);
    }

    while !expired() {
        let Some(directory) = readers.last_mut() else {
            break;
        };
        let Some(frame) = walk.stack.last_mut() else {
            break;
        };
        let name = match directory.next() {
            Ok(Some(name)) => name,
            end => {
                let partial = match directory.stat(None) {
                    Ok(stat) => {
                        frame.observe(stat);
                        end.is_err() || frame.changed != stat.changed
                    }
                    Err(_) => true,
                };
                close_frame(
                    walk,
                    &mut scan.volume,
                    &path,
                    core.clock.now_unix_ms(),
                    partial,
                );
                readers.pop();
                path.pop();
                continue;
            }
        };
        frame.position = directory.position();
        walk.visited = walk.visited.saturating_add(1);
        match directory.stat(Some(&name)) {
            Ok(stat) if !folders.contains(root.mount, stat) || stat.symlink => {}
            Ok(stat) if !stat.directory => {
                if !stat.linked || walk.links.insert((stat.device, stat.inode)) {
                    frame.totals.add(Totals::from_stat(stat));
                } else {
                    frame.totals.newest_mtime = frame.totals.newest_mtime.max(stat.mtime);
                }
            }
            Ok(stat) => match open_child(Some(directory), &name, root.mount, folders) {
                Ok(Some((mut child, stat))) => {
                    path.push(&name);
                    let child_frame = Frame::new(name, folders.kind(&path), stat);
                    if readers.len() >= MAX_DEPTH
                        || child.start(child_frame.position, &expired).is_err()
                    {
                        walk.stack.push(child_frame);
                        close_frame(walk, &mut scan.volume, &path, now, true);
                        path.pop();
                        continue;
                    }
                    walk.stack.push(child_frame);
                    readers.push(child);
                }
                Err(_) => {
                    path.push(&name);
                    let child_frame = Frame::new(name, folders.kind(&path), stat);
                    walk.stack.push(child_frame);
                    close_frame(walk, &mut scan.volume, &path, now, true);
                    path.pop();
                }
                Ok(None) => {}
            },
            Err(_) => {
                frame.totals.partial = true;
                walk.uncertain.insert(display_path(&path.join(name)));
            }
        }
    }
    if walk.stack.is_empty() {
        scan.walk = None;
    }
    Ok(())
}

fn open_child(
    parent: Option<&UsageDirectory>,
    name: &std::ffi::OsStr,
    mount: u64,
    folders: &Folders,
) -> io::Result<Option<(UsageDirectory, UsageStat)>> {
    let parent = parent.ok_or(io::ErrorKind::InvalidInput)?;
    let directory = UsageDirectory::open(Some(parent), name)?;
    let stat = directory.stat(None)?;
    Ok(folders.contains(mount, stat).then_some((directory, stat)))
}

fn close_frame(walk: &mut Walk, volume: &mut VolumeUsage, path: &Path, now: u64, partial: bool) {
    let Some(mut frame) = walk.stack.pop() else {
        return;
    };
    frame.totals.partial |= partial;
    if partial {
        walk.uncertain.insert(display_path(path));
    }
    if let Some(parent) = walk.stack.last_mut() {
        parent.totals.add(frame.totals);
        if let Some(kind) = frame.kind {
            let name = display_path(path);
            walk.seen.insert(name.clone());
            put_entry(volume, frame.totals.entry(name, kind, now));
        }
    } else if !walk.uncertain.contains("") {
        volume.entries.retain(|entry| {
            walk.seen.contains(&entry.path)
                || Path::new(&entry.path).ancestors().any(|path| {
                    path.to_str()
                        .is_some_and(|key| walk.uncertain.contains(key))
                })
        });
    }
}

fn put_entry(volume: &mut VolumeUsage, entry: UsageEntry) {
    if let Some(existing) = volume.entries.iter_mut().find(|row| row.path == entry.path) {
        if entry.complete || !existing.complete {
            *existing = entry;
        }
    } else {
        volume.entries.push(entry);
    }
}

impl Walk {
    fn path(&self) -> PathBuf {
        self.stack.iter().map(|frame| &frame.name).collect()
    }

    fn project(&self, volume: &mut VolumeUsage) {
        let mut path = self.path();
        let mut total = Totals {
            partial: true,
            ..Totals::default()
        };
        let mut pending = Vec::new();
        for frame in self.stack.iter().rev() {
            total.add(frame.totals);
            if let Some(kind) = frame.kind {
                put_entry(
                    volume,
                    total.entry(display_path(&path), kind, volume.measured_at),
                );
            }
            pending.push(if path.as_os_str().is_empty() {
                ".".into()
            } else {
                display_path(&path)
            });
            path.pop();
        }
        pending.reverse();
        volume.progress = Some(UsageProgress {
            visited: self.visited,
            pending,
        });
    }
}

// OsStr's debug representation escapes non-UTF-8 and control bytes without
// merging differently named folders into the same row.
fn display_path(path: &Path) -> String {
    let quoted = format!("{:?}", path.as_os_str());
    quoted
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(&quoted)
        .to_owned()
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let file = match crate::os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io("cannot read", path, &error)),
    };
    serde_json::from_reader(BufReader::new(file))
        .map(Some)
        .map_err(|error| Error::unknown_state(format!("cannot parse {}: {error}", path.display())))
}

fn save(root: &Path, checkpoint: &Checkpoint) -> Result<()> {
    // The checkpoint is authoritative. If the process ends between renames,
    // the previous public cache remains readable until the next publication.
    write(&root.join(WALK_FILE), checkpoint)?;
    let mut volumes: Vec<_> = checkpoint
        .scans
        .iter()
        .filter(|scan| scan.last_attempt.is_some())
        .map(|scan| {
            let mut volume = scan.volume.clone();
            volume.progress = None;
            if let Some(walk) = &scan.walk {
                walk.project(&mut volume);
            }
            volume
                .entries
                .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
            volume
        })
        .collect();
    volumes.sort_by(|a, b| a.name.cmp(&b.name));
    write(
        &root.join(CACHE_FILE),
        &UsageCache {
            schema: CacheSchema::V1,
            volumes,
        },
    )
}

fn write(path: &Path, document: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(document).map_err(|error| {
        Error::unknown_state(format!("cannot encode {}: {error}", path.display()))
    })?;
    crate::state::publish(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clock, FakeOs, ManualClock, VolumeRegistration};
    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt};
    use std::sync::Arc;

    struct Fixture {
        _temp: crate::testing::TempDir,
        barge: Barge,
        volume: Volume,
        mount: PathBuf,
        clock: Arc<ManualClock>,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = crate::testing::TempDir::new("usage").unwrap();
            let mount = temp.folder("volume").unwrap();
            let os = Arc::new(FakeOs::with_volume(
                &mount,
                "01234567-89AB-CDEF-0123-456789ABCDEF",
                1_024,
            ));
            let clock = Arc::new(ManualClock::new(100 * HOUR_MS));
            let barge = Barge::open_with(temp.child("state"), os, clock.clone()).unwrap();
            let volume = barge
                .register_volume(VolumeRegistration::new("Test", &mount))
                .unwrap();
            Self {
                _temp: temp,
                barge,
                volume,
                mount,
                clock,
            }
        }

        fn segment(&self, folders: &Folders, checkpoint: &mut Checkpoint, steps: usize) {
            let slot = prepare_scan(checkpoint, self.volume.spec());
            let remaining = Cell::new(steps);
            advance(
                &self.barge.core,
                &self.volume,
                folders,
                &mut checkpoint.scans[slot],
                || {
                    let left = remaining.get();
                    remaining.set(left.saturating_sub(1));
                    left == 0
                },
            )
            .unwrap();
        }

        fn folders(&self) -> Folders {
            let mut folders = Folders::registered(self.volume.spec(), &Layout::default(), &[]);
            folders.classes.push("builds".into());
            folders
        }

        fn publish(&self, checkpoint: &Checkpoint) -> VolumeUsage {
            save(self.barge.state_dir(), checkpoint).unwrap();
            self.barge.usage().unwrap().unwrap().volumes.remove(0)
        }

        fn reopen(&self) -> Checkpoint {
            read(&self.barge.state_dir().join(WALK_FILE))
                .unwrap()
                .unwrap()
        }
    }

    #[test]
    fn small_segments_resume_across_buffers_and_an_unpublished_segment() {
        let fixture = Fixture::new();
        let build = fixture.mount.join("builds");
        let wide = build.join("project");
        let loose = fixture.mount.join("loose");
        let foreign = wide.join("nested-mount");
        let outside = fixture._temp.folder("outside").unwrap();
        for path in [&wide, &loose, &foreign] {
            fs::create_dir_all(path).unwrap();
        }
        let sparse = fs::File::create(wide.join("sparse")).unwrap();
        sparse.set_len(2 * 1024 * 1024 * 1024).unwrap();
        let ordinary = wide.join("ordinary");
        fs::write(&ordinary, [1_u8; 8192]).unwrap();
        fs::hard_link(&ordinary, loose.join("hard-link")).unwrap();
        fs::write(foreign.join("do-not-count"), [2_u8; 8192]).unwrap();
        fs::write(outside.join("target"), [3_u8; 8192]).unwrap();
        symlink(outside, wide.join("symlink")).unwrap();
        for n in 0..1_600 {
            fs::File::create(wide.join(format!(
                "entry-name-wide-enough-to-fill-several-buffers-{n:04}"
            )))
            .unwrap();
        }
        let mut folders = fixture.folders();
        folders.foreign_inode = Some(fs::metadata(&foreign).unwrap().ino());
        let mut full = Checkpoint::default();
        fixture.segment(&folders, &mut full, usize::MAX);
        let expected = fixture.publish(&full);
        assert!(expected.progress.is_none());
        assert_eq!(expected.entries.len(), 3);
        let class = expected
            .entries
            .iter()
            .find(|row| row.path == "builds")
            .unwrap();
        let area = expected
            .entries
            .iter()
            .find(|row| row.path == "builds/project")
            .unwrap();
        let loose_row = expected
            .entries
            .iter()
            .find(|row| row.path == "loose")
            .unwrap();
        assert_eq!(class.kind, UsageKind::BargeClass);
        assert_eq!(area.kind, UsageKind::BargeArea);
        assert_eq!(loose_row.kind, UsageKind::Unmanaged);
        assert!(expected.entries.iter().all(|row| row.complete));
        assert_eq!(area.files + loose_row.files, 1_602);
        let charged = |path| fs::metadata(path).unwrap().blocks() * 512;
        assert_eq!(class.bytes, area.bytes + charged(&build));
        assert_eq!(
            area.bytes + loose_row.bytes,
            charged(&ordinary)
                + charged(&wide)
                + charged(&loose)
                + sparse.metadata().unwrap().blocks() * 512
        );
        let newest_ms = |path| u64::try_from(fs::metadata(path).unwrap().mtime()).unwrap() * 1000;
        assert!(area.newest_mtime >= newest_ms(&ordinary));

        // Allow a whole Linux read-ahead buffer to be replayed as well as
        // new entries; the 1,600-entry tree still needs multiple segments.
        const SEGMENT_STEPS: usize = 600;
        let mut sliced = Checkpoint::default();
        fixture.segment(&folders, &mut sliced, SEGMENT_STEPS);
        let initial = fixture.publish(&sliced);
        assert!(initial.progress.as_ref().unwrap().visited > 0);
        assert!(initial.entries.iter().any(|row| !row.complete));
        fixture.segment(&folders, &mut sliced, SEGMENT_STEPS);
        let interrupted_at = sliced.scans[0].walk.as_ref().unwrap().visited;
        drop(sliced);
        let mut resumed = fixture.reopen();
        let saved_at = resumed.scans[0].walk.as_ref().unwrap().visited;
        assert_eq!(saved_at, initial.progress.unwrap().visited);
        assert!(interrupted_at > saved_at);
        for _ in 0..100 {
            fixture.segment(&folders, &mut resumed, SEGMENT_STEPS);
            let found = fixture.publish(&resumed);
            if found.progress.is_none() {
                assert_eq!(found.entries, expected.entries);
                return;
            }
            resumed = fixture.reopen();
        }
        panic!("the saved cursor failed to finish");
    }

    #[test]
    fn interrupted_cursor_replay_keeps_its_position_and_resumes() {
        let fixture = Fixture::new();
        let folder = fixture.mount.join("loose");
        fs::create_dir(&folder).unwrap();
        for n in 0..200 {
            fs::write(folder.join(n.to_string()), b"data").unwrap();
        }
        let folders = fixture.folders();
        let mut checkpoint = Checkpoint::default();
        fixture.segment(&folders, &mut checkpoint, 30);
        let before = fixture.publish(&checkpoint).progress.unwrap().visited;
        let checks = Cell::new(0);
        advance(
            &fixture.barge.core,
            &fixture.volume,
            &folders,
            &mut checkpoint.scans[0],
            || {
                let count = checks.get();
                checks.set(count + 1);
                count >= 1
            },
        )
        .unwrap();
        assert_eq!(checkpoint.scans[0].walk.as_ref().unwrap().visited, before);
        let partial = fixture.publish(&checkpoint);
        assert!(partial.progress.is_some());
        let mut resumed = fixture.reopen();
        fixture.segment(&folders, &mut resumed, usize::MAX);
        let completed = fixture.publish(&resumed);
        assert!(completed.progress.is_none());
        let row = completed
            .entries
            .iter()
            .find(|row| row.path == "loose")
            .unwrap();
        assert_eq!(row.files, 200);
        assert!(row.complete);
    }

    #[test]
    fn a_refresh_keeps_the_previous_complete_entry_until_it_finishes() {
        let fixture = Fixture::new();
        let folder = fixture.mount.join("loose");
        fs::create_dir(&folder).unwrap();
        for n in 0..30 {
            fs::write(folder.join(n.to_string()), [1_u8; 4096]).unwrap();
        }
        let folders = fixture.folders();
        let mut checkpoint = Checkpoint::default();
        fixture.segment(&folders, &mut checkpoint, usize::MAX);
        let old = fixture.publish(&checkpoint);
        fixture.clock.advance(49 * HOUR_MS);
        fs::write(folder.join("new"), [2_u8; 8192]).unwrap();
        fixture.segment(&folders, &mut checkpoint, 10);
        let running = fixture.publish(&checkpoint);
        assert!(running.progress.is_some());
        let entry = &running
            .entries
            .iter()
            .find(|row| row.path == "loose")
            .unwrap();
        assert_eq!(
            Some(*entry),
            old.entries.iter().find(|row| row.path == "loose")
        );
        assert!(entry.stale_at(fixture.clock.now_unix_ms()));
        fixture.segment(&folders, &mut checkpoint, usize::MAX);
        let finished = fixture.publish(&checkpoint);
        let entry = finished
            .entries
            .iter()
            .find(|row| row.path == "loose")
            .unwrap();
        assert_eq!(entry.files, 31);
        assert!(!entry.stale_at(fixture.clock.now_unix_ms()));
    }

    #[test]
    fn unknown_cache_is_refused_and_preserved() {
        let fixture = Fixture::new();
        let path = fixture.barge.state_dir().join(CACHE_FILE);
        let unknown = br#"{"schema":"barge.usage/2","volumes":[]}"#;
        fs::write(&path, unknown).unwrap();
        let read_error = fixture.barge.usage().unwrap_err();
        assert_eq!(read_error.kind(), crate::ErrorKind::UnknownState);
        assert!(read_error.to_string().contains("barge.usage/2"));
        let maintain_error = fixture
            .barge
            .maintain(crate::MaintainOptions::default())
            .unwrap_err();
        assert_eq!(maintain_error.kind(), crate::ErrorKind::UnknownState);
        assert_eq!(fs::read(path).unwrap(), unknown);
    }
}
