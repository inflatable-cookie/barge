# Resources and bindings

Status: design approved by Tom, 2026-11-18. Tom dropped the `setting`
adapter design on 2026-12-11. The lean storage core in
[architecture](architecture.md) is the mechanism this design builds on.

## Volume registration

On Linux, register a filesystem root or a btrfs subvolume mounted at its own
mount point, with a canonical UUID available through `/dev/disk/by-uuid`.
Btrfs subvolumes use the filesystem UUID and subvolume ID as their identity;
the top-level subvolume uses the plain UUID. Subvolumes share the filesystem's
free space. Bazzite's `/var/home` can be registered directly. Barge refuses
subfolder bind mounts and mounts whose identity cannot be resolved. Filesystems
with noncanonical UUIDs, such as short FAT IDs, cannot currently be registered.

`barge status` summarizes volume state, free space against reserve and floor,
and RAM configuration, with a hint to run `barge doctor` for the issue count.
`barge status --storage` retains the volume and area detail; `barge volume list`
also lists the volumes. Status and overview paths do not populate `displaced_at`;
`barge doctor` reports displaced folders instead. This compatibility change was
approved by the planner on 2026-12-06.

## The problem

Moving data to a registered external volume was never one move. Each placement
changed something that matters in a different place:

- Paseo's worktree root in `~/.paseo/config.json`;
- Nucleus's `workRoot` in `~/.nucleus/settings.json`;
- symlinks at `~/.cargo/registry` and `~/.cargo/git`;
- Oxide's pool and outputs;
- Effigy's inherited scratch;
- hand-written scratch rules in several repositories' `AGENTS.md`;
- Colima profile mounts: they remain operator-managed unless Barge provisions
  the profile, in which case it applies Effigy's typed mount inputs (Q-009).

Barge provides a small policy surface to declare where each kind of data lives,
record managed links, and report when those links drift. Operators manage other
tools' own location settings.

## Model

### Resource classes

A **class** is one kind of heavy developer data. It declares:

- **durability:** `expendable` (Barge may prune it) or `kept` (Barge never
  deletes it);
- **lifecycle:** expiry and pruning for expendable classes; none for kept ones;
- **owner:** whether Barge owns its roots (scratch, consumer
  areas) or another tool owns the contents and Barge only places them (worktrees, caches,
  VM disks);
- **absent policy:** `Fail` or `Fallback(path)`, as for areas today.

The six resource classes:

| Class | Durability | Contents owned by | Examples |
|---|---|---|---|
| `scratch` | expendable, with expiry | Barge | test runs, agent scratch per project |
| `worktrees` | expendable, LRU | the consumer | Paseo and Nucleus workspaces |
| `builds` | expendable, LRU | the consumer, via areas | Oxide's pool and outputs |
| `caches` | expendable, LRU | the tool | Cargo registry and git, npm, bun, pip |
| `vms` | kept | the tool | Colima disks, Tart's home, Parallels VMs |
| `archives` | kept | the operator | archives and old projects |

### Scratch and expiry

Every `barge scratch new` root expires automatically. When `--ttl` is omitted,
it uses the account default in `scratch-defaults.json`, which defaults to
**24 hours** (`86400s`), so forgotten roots are reclaimed on schedule.

Account scratch defaults (`scratch-defaults.json`, `barge.scratch-defaults/1`)
set the preferred `volume`, optional `fallback` volume, and default `ttl_s` for
all projects:

- Set or inspect defaults with `barge scratch defaults [--volume V] [--fallback F] [--ttl DUR]`
  (clearing optional fields with `--clear-volume`, `--clear-fallback`, `--clear-ttl`),
  and view them under `Storage` in `barge status`.
- When `barge scratch new --label <what>` omits `--project`, it defaults to the
  main repository's name from Git's common directory (including linked
  worktrees and bare repositories), or the current directory's name outside a
  Git repository.
- When `--volume` is omitted, Barge uses the configured default volume (and
  optional fallback). If no defaults are configured and only one registered
  volume exists (every registered disk or RAM volume is scratch-capable), it
  uses that volume; otherwise it refuses with a one-line hint naming
  `barge scratch defaults`.
- Explicit `--project`, `--volume`, `--fallback` and `--ttl` override the
  defaults. The library exposes the same resolution through
  `Barge::scratch_default` and `Barge::scratch_new`.

When a caller finishes early, `barge scratch done <path|id>` deletes the root
through the area eviction path, respecting cooperative holds and pins. Barge
uses `done` rather than `release` because [surface](contracts/surface.md#wording)
reserves `release` for ending a lease on a run, service or container, and
storage library terminology uses "release" for dropping a cooperative `flock`
hold.

### Roots come only from Barge

Callers must create roots through Barge: `barge scratch new` on the command
line, or `Barge::scratch_new` and `Scratch::create` in the library. Barge writes
the root's marker, its ID and its activity record, and that ID is what pins and
`scratch done` use. A folder without a `.barge-root.json` marker is not a
recognized root, whatever made it, and Barge does not treat it as one:

- `barge root list` and `barge doctor` name it as a kept entry, with the reason
  `no .barge-root.json: not a recognized Barge root`;
- `barge maintain` keeps it in report mode. In delete mode it follows the
  straggler rule below: it is deleted only once nothing in it has changed within
  the grace period and no hold is taken. A pin cannot protect it, because pins
  are keyed by root ID;
- it is never evicted as a root.

A folder made with `mkdir`, including one recreated by hand after its volume was
lost or ejected, has no marker, ID or activity record, so it is not a root. To
recreate a root, call `barge scratch new` again rather than `mkdir`. A recreated
root keeps no pins or activity from the root it replaces.

### Global skill

Per Tom's 2026-12-06 [ruling](vision.md#direction), agent guidance lives in a
general-purpose global `barge` skill bundled inside the binary (`skills/barge/SKILL.md`
via `include_str!`), keeping machine paths and volume names out of per-repo files:

- `barge skill install` writes `~/.agents/skills/barge/SKILL.md` plus a
  `.barge-skill.json` ownership marker and links `~/.claude/skills/barge` to it.
  It refuses to overwrite any foreign file, directory or symlink not written by
  Barge.
- `barge skill install --check` reports `current`, `stale`, `missing` or `foreign`
  read-only (exiting 0 when `current`, 1 otherwise).
- `barge skill uninstall` removes only what Barge wrote, leaving foreign files and
  symlinks untouched.
- `barge status` notes a missing, stale or unmanaged skill in one line under
  `Storage`, and `barge maintain` automatically refreshes an already-installed
  Barge-owned skill when the embedded version changes without ever installing one
  that is missing.

### RAM-backed scratch

Register a RAM volume alongside the disk volumes with `volume add-ram`.
The same registry gives scratch, status and sweep one name for the volume even
after a reboot. A RAM volume is dedicated to scratch. The
[setup guide](../install-scratch.md) covers macOS and Linux.
Managed RAM volume roots are created with mode `0755`. New managed volumes use
`/Volumes/barge-ram` (or a numbered suffix if occupied), with scratch directly
under the mount. Existing registrations retain their layout until explicitly
migrated. Barge checks both the ownership marker and APFS UUID before use.
On macOS, Barge formats a new managed volume as the calling user, creates
`.fseventsd/no_log`, and remounts it with ownership enforced. The remount
activates the FSEvents opt-out and makes file ownership and modes apply.
Spotlight indexing is disabled for these RAM images. For an older volume
without the opt-out, new scratch requests ask you to save any needed contents
and run `barge volume eject <name>` while idle. The next request recreates the
volume, clearing its old journal. `barge doctor` also flags old mounts that
ignore ownership. Linux tmpfs already enforces ownership.

A RAM scratch path is `<mount>/scratch/<project>/<label>-<16 hex>`. Its byte
length is the mount length plus 27 plus the project and label byte lengths.
For `/Volumes/barge-ram`, project `nucleus` and a 10-byte label, it is 62
bytes; allow room for socket names and any numbered mount suffix. Linux tmpfs
uses the same layout at the operator-supplied mount.

`scratch new --volume RAM --fallback Stash` tries RAM first, then the named
scratch drive. The library takes the same ordered preference through
`Barge::scratch_preferred`. Each candidate uses its own area, so a fallback
root stays holdable and sweepable when RAM becomes available again. Ordered
requests keep disk roots under `<volume base>/scratch/.preferred/<project>`
and use only the named registered volumes. The JSON response names the
selected volume.

Barge sweeps expired idle RAM scratch before checking free space. The reserve
defaults to 25% of the declared size or 256 MiB, whichever is larger.
`--reserve` overrides it. Barge tries the next volume when RAM is unavailable
or free space is below the reserve. A run that fills its disk receives the
filesystem's normal `ENOSPC` error. Use `scratch sweep --volume <name>`
to sweep either location directly.

### Housekeeping

`barge maintain` runs one idempotent pass over every registered volume (including
an attached RAM volume, without mounting an absent one). It sweeps expired idle
scratch roots, checks loose-scratch stragglers inside registered `scratch` class
folders, and reaps leftover entries in Barge area `.trash/` folders, respecting
holds, pins and ownership markers identically to `scratch sweep` and `evict`. It
never follows symlinks and never deletes inside folders outside Barge's
registered `scratch` class folders.

**Loose-scratch expiry (straggler sweep)** (Tom, 2026-12-06): inside Barge's
`scratch` class folders, top-level entries (and entries under project folders)
that are not Barge-owned roots are stragglers. Exclusions and cooperative holds
are checked before an age walk. An entry is eligible once its newest sampled
`mtime` is older than the configured grace period:

- Trees within the 1,000-entry bound use a complete no-follow walk. Larger
  trees use a breadth-first sample of up to 1,000 entries, including directory
  mtimes. A recent mtime in the sample keeps the entry; an all-old sample
  expires it in that pass. Symlinks are never followed. The maintain report
  records whether each decision used a full walk or a sample.
- **Bound open handles, not just entries:** the straggler breadth-first walk
  queues each pending folder's name path and observed device and inode, never
  an open descriptor. When its turn comes it reopens the folder from the
  already-opened root with `openat(O_NOFOLLOW)`, verifies the same device and
  identity, and holds only the path being crossed, so handles depend on depth
  and not on tree width (launchd's 256-file soft limit cannot be exhausted by a
  wide tree). Removal and size measurement are depth-first and hold only the
  current path; the usage walk's checkpoint stack is likewise capped by depth.
  A folder replaced while queued is never walked as the original.
- The report's inspection string is `full`, `sample`, `incomplete`, or `skipped`;
  dispositions are `fresh`, `expired`, `pending`, or `protected`. Candidate
  actions are `reported`, `would_delete`, `deleted`, `pending`, or `kept`.
  `pending` means either the age walk or a deadline-bounded delete will resume
  on a later pass. When an inspection cannot finish for a reason other than the
  time budget (for example an unreadable folder, a replaced folder or the depth
  cap), the leftover stays pending and the reason is recorded in `maintain.json`
  as `complete: false`, `error`, and `straggler_scan_incomplete: true`;
  `barge status` shows the failed run with that reason instead of a clean run.
  The reason is classified by the failure itself, even when the deadline has
  also expired, and is kept together with any other pass error or per-entry
  sweep failure (including a failed scratch-root or trash deletion) in `error`.
  A failed entry met at the deadline stays before the saved cursor so the next
  pass retries it. The reasons use the existing fields, so pinned readers stay
  compatible. The `maintain-report` document also carries the first per-entry
  failure in `entry_error`; the human summary prints that failure instead of a
  deadline pause, and the command exits 1 when it is present. Only a genuine
  time-limit pause says `paused` and still exits 0, so the hourly schedule keeps
  running on its next interval when a pass fails.
- **Accepted sampling limit (Tom, 2026-12-07):** a recent file deeper than the
  sample can be missed when all sampled entries are old. Such a tree can then
  expire; tools that need stronger protection must hold it or exclude its path.
  The configured grace period remains unchanged at 7 days by default.
- Bytes from a sample or unfinished walk are a lower bound. `maintain.json` and
  `barge status` include entries whose walk is still pending, and label the
  reported byte total as a lower bound.

- **Configuration (`maintain-config.json` in account state):** strictly parsed,
  optional file with `schema: "barge.maintain-config/1"`, `straggler_mode`
  (`"report"` or `"delete"`), `straggler_grace_s` (seconds; default **7 days**,
  `604800`, with `0` disabling the straggler sweep), and `straggler_exclude`
  (array of relative paths under a scratch class folder, default `[]`). It may
  also contain `budget_s` (integer seconds, from 1 to 3,000; default **300**).
  The hourly scheduled job uses this budget; `barge maintain --budget` overrides
  it for one run. The 50-minute maximum leaves ten minutes before the next
  hourly pass. Barge omits `budget_s` unless it is explicitly set.
- **Pinned-consumer compatibility:** until Oxide and Nucleus have both bumped
  their Barge pins to a revision that accepts `budget_s`, leave this field out
  of the shared file. Their current pin, `ef4af12d781a6dbd36f0ee9406f78e536e5ff697`,
  rejects unknown fields in `MaintainConfig`; adding `budget_s` early makes
  those older readers refuse the file.
- **Default report-only mode:** Barge ships with `straggler_mode: "report"` so
  `barge maintain` logs candidates and records their remaining count and bytes in
  `maintain.json` without moving or deleting them until the operator switches
  `straggler_mode` to `"delete"`. In `"delete"` mode (when not `--dry-run`),
  expired stragglers are renamed into area `.trash/` and deleted there. A tree
  delete pauses between entries at the maintenance deadline; its marked trash
  wrapper remains for the next pass to resume. A claim failure keeps that entry
  with its reason, marks the run incomplete and does not stop its neighbours.
  After a permission-denied claim, Barge may add owner write to the opened,
  eligible directory it owns and retry once. Trash deletion similarly repairs
  missing owner permissions per owned directory without following symlinks.
- **Claiming an excluded subfolder:** a tool that owns its own subfolder under
  the `scratch` class claims it by adding a glob path relative to the scratch
  class folder (for example `"nucleus/r"` or `"nucleus/run-*"`) to
  `straggler_exclude` in `maintain-config.json`. Excluded paths are never swept
  even in `"delete"` mode and are listed under `excluded` in the maintain report.
- **Visibility:** `barge status` (Storage section) and the app's Storage view
  show the straggler count and total size from the last maintain run. When a
  pass pauses before finishing its straggler scan, `maintain.json` records
  `straggler_scan_incomplete: true` and `barge status` shows
  "Stragglers: scan incomplete (paused); N found so far" instead of
  presenting the partial count as final. A non-budget inspection failure also
  records the reason in `error` with `complete: false`, so the Housekeeping
  line reports the failed run and its reason and the Stragglers line marks the
  scan interrupted.

To avoid stalling interactive builds or walking unbounded trees, `maintain`
runs at utility disk I/O priority (`setiopolicy_np` `IOPOL_UTILITY` on macOS,
best-effort class level 7 on Linux — never throttle or the idle class, which
starved a run for hours on a busy disk in 2026-12) and bounds each run in time
(default 5 minutes, configured for scheduled runs with `budget_s`, or overridden
for one run with `--budget`). When a pass hits its time bound, it saves a cursor
in `maintain.json` and resumes from that point on
the next run. A watchdog ends the process once budget plus a 2-minute grace
period has passed, even if the main pass is stuck in a syscall: it records an
incomplete run (`complete: false`, `budget_exceeded: true`) and the lock
releases with the process. Trash-then-delete is resumable, so the next run
picks up from the saved cursor. Area locks inside maintain use a bounded wait
that respects the deadline and skip the area this pass with a kept reason
instead of blocking. Each real run also marks itself live in `maintain.json`
(`running_since_unix_ms`) and clears the mark when it records its result, so
`barge status` shows "running for Xm" while a run holds the lock, "last run
incomplete (budget)" after the watchdog stopped it, and "last run incomplete
(interrupted)" when a live mark outlives its lock. Each real run records its
finish time, reclaimed bytes and entries, completion flag, straggler
mode/count/bytes, the usage duration or whether that phase was skipped, and any
failure in `maintain.json` — a Barge-only state file
outside the shared files.
`barge status` shows Housekeeping and Stragglers lines in Storage, and the app's
Storage view shows a quiet line that turns prominent only on failure. `--dry-run`
previews what would be reclaimed and lists straggler candidates without deleting
anything, mounting RAM, or recording a run. In a dry run, `preview_trash_paths`
names the area-trash entries among the deleted paths so the app separates them
from expired scratch.

Operators opt into hourly background runs once with `barge maintain install`
and remove them with `barge maintain uninstall`; the scheduled job runs plain
`barge maintain` so its config budget applies. Install rewrites a Barge-managed
job carrying an explicit `--budget` and reports the normalization. Upgrades
never install timers automatically. See [the housekeeping schedule guide](../install-maintain.md).

`volume remove <name>` forgets a volume and the area declarations that name it.
It never leaves a record pointing at a volume that is gone: an area record left
behind made `volume list` and `status` refuse the whole account on 2026-12-06.

- It refuses, naming them, while any root exists in an area on the volume,
  whether held, pinned or idle: evict or prune them first. A forgotten idle
  root would be untracked data.
- It refuses while the layout still places a class on the volume, naming the
  classes: a placement naming a forgotten volume is drift every later status
  reports, so the class moves first.
- The areas on the volume hold no roots at that point, so their declarations go
  with the volume record.
- A managed RAM disk is ejected first, under the same rules; a tmpfs mount
  belongs to the operator and stays attached.

Removal never deletes data: a root's folder stays where it is until it is
evicted.

The declaration lives in `volumes.json` beside the disk volumes, with the
`ram` object that names its size and source: one registry, by Tom's
[2026-12-06 ruling](vision.md#direction) against a separate RAM file. A consumer
pinned to an older Barge may not know that object, so the file is read leniently
and every writer keeps the fields it does not understand
([consumption](contracts/consumption.md#forward-compatibility)).

**Run evidence is scratch** (Tom, 2026-11-18). A tool's run evidence is placed
under the `scratch` class, `scratch/<tool>/…`, with that tool's own expiry;
there is no separate class for it. A stored layout that still names `evidence`
is refused, naming the retired class, rather than misread.

**Durability belongs to the class, not the volume** (Tom, 2026-11-18). The
volume's availability says whether it can currently be used; its stored
`durability` field is descriptive metadata and does not set class policy. A
volume can hold classes of either durability. Each class is placed on one
registered volume, and different classes can live on different volumes. One
drive can hold both expendable and kept classes. A second drive can take some
classes over by moving them (see [Moving a class](#moving-a-class)).
Kept classes sit outside every expendable area (Q-006), so pruning can never
reach them.

### Storage usage

Every live maintain pass sweeps first, using up to four fifths of its budget,
then measures usage with the remaining time. Sweep decisions do not use the
usage cache. A stalled usage operation cannot prevent that sweep from running;
a slow sweep can leave no time for usage. Usage shares its time across present
registered volumes and checkpoints every ten seconds of walk time and at the
end of each segment. The watchdog still bounds the whole process. A single
filesystem call or checkpoint write can overrun a deadline. Dry runs use the
whole budget for sweeping and leave usage state alone.

Each scan samples filesystem used bytes and free bytes available to the account.
It reports top-level folders and the direct subfolders of registered class
folders, including classes placed below the volume's top level. Paths are relative
to the mount. A parent total includes its child rows. Unmanaged folders are
measured with the same read-only walk. It counts allocated 512-byte blocks,
including directory blocks, and attributes a hard-linked inode to the first
folder encountered in the scan. It reads directory entries and metadata and
skips symlinks and nested mounts. On Linux, Btrfs subvolumes reached as folders
are included and share the filesystem's capacity reading. The Linux walk uses
mount IDs from `statx` (Linux 5.8 or later) to distinguish bind mounts.

Account state holds an atomic, strictly parsed `usage.json` (`barge.usage/1`).
Its entries carry bytes, file count, newest mtime, completion time and whether
the observation is complete. The separate checkpoint carries the directory
cursor, partial totals and hard-link identities. The next pass resumes from
that checkpoint. The public cache keeps the last complete row while its
replacement is being measured. New rows can appear as partial while they are
in progress or when part of the tree was unreadable or changed during the walk.
When usage reaches its deadline, the checkpoint and partial cache are published
as soon as the current measured segment ends. `maintain.json` records how long
the phase ran, or that it was skipped; `barge status` shows the same.
Measurements reflect a live filesystem over the scan interval.

`barge usage [--volume NAME] [--json]` reads the full cached breakdown in size
order. It marks observations older than 48 hours as stale and lists completed
folders with a newest mtime older than seven days as cleanup candidates.
Candidates are informational. `barge status` shows the largest three cached
rows per volume and the age of the oldest of those rows. Both report an
unreadable cache and rely on maintenance for measurement.


### Layout

The **layout** places each class on a volume and a folder under its `root_dir`
(or the mount when `root_dir` is empty). Survey lists items at that same base.
It has two copies, with one authority:

- **The account layout** (`layout.json` in account state, `barge.layout/1`) is
  the authority on this machine. It covers every volume, so Barge still knows
  where each class belongs while a drive is absent: `barge path scratch` with
  its registered volume unplugged applies that class's absent policy rather than
  guessing
  (Tom, 2026-11-18).
- **The volume record** (`<mount>/.barge/layout.json`) lists the classes that
  volume holds and their folders. Barge rewrites it whenever the account layout
  changes. It lets a drive describe itself: another machine, or a fresh
  account, can import it on registration instead of rediscovering the folders.
  `barge doctor` reports any disagreement between the two copies, and the
  operator picks which one wins. Barge never resolves it silently.

```json
{
  "schema": "barge.layout/1",
  "classes": {
    "scratch":   { "volume": "<volume>", "path": "scratch" },
    "worktrees": { "volume": "<volume>", "path": "worktrees" },
    "builds":    { "volume": "<volume>", "path": "builds" },
    "caches":    { "volume": "<volume>", "path": "caches" },
    "vms":       { "volume": "<volume>", "path": "vms" },
    "archives":  { "volume": "<volume>", "path": "archives" }
  }
}
```

A consumer area (`oxide/pool`) sits inside its class folder by default
(`builds/oxide/pool`). Oxide's pool and outputs use `builds/oxide/pool` and
`builds/oxide/outputs` within the registered external volume
([architecture](architecture.md#layout-on-a-volume)). The class folder names
above describe the conventional layout; the account layout names the registered
volume for each class.

### Bindings

Consumers reach a class in several ways. Barge records `link` bindings and
retains legacy `workflow` records:

| Kind | How the consumer learns the location | Barge's part |
|---|---|---|
| `linked` | links the library and asks it | none: always current |
| `queried` | runs `barge path <class>` or `eval "$(barge env)"` | none: always current |
| `link` | a symlink at the tool's own path | Barge owns the link, records it, and can undo it |
| `workflow` (retired) | legacy `AGENTS.local.md` in a repository | retired by Tom's 2026-12-06 ruling; `barge init --remove` deletes Barge-written copies and `doctor` / `init --check` report leftovers as stale |

`linked` and `queried` consumers ask Barge for their location; `link` bindings
serve tools that use their own paths. Barge does not write tool settings.

Bindings are per machine, stored in account state (`bindings.json`,
`barge.bindings/1`). Each record holds the consumer, class, kind, target (link path or repository), the value Barge applied, when it applied it,
and what was there before, so link undo restores it exactly.

The `link` kind's rules:

- `plan` shows the exact before and after, with the destination already resolved
  as the link will hold it; `apply` takes that plan document back, so the entry
  it observed (including which real directory or file) and the resolved
  destination it reviewed are what it enforces, and it refuses a target or a
  destination that changed since;
- `adopt` records a symlink that already points into a class folder without
  changing it;
- `undo` restores the prior state exactly: nothing, an older link, or a real
  entry Barge preserved. It recognises the link by what it resolves to, as
  doctor does, so a link `adopt` found written with a relative path or through a
  symlinked folder is still the link it removes. A failed undo leaves the
  applied link and its record in place;
- one target belongs to one consumer: a second consumer is refused, even through
  an equivalent path;
- a real directory or file is only replaced when the plan shows it and the
  caller passes the explicit replace. It is renamed beside the link
  (`<name>.barge-prior`) and undo renames it back; moving data is not part of
  this kind;
- a destination is an existing folder or regular file inside the class folder,
  and Barge never creates it. A VM disk is a regular file, so both are
  destinations; the value is resolved first, so a link that leaves the class
  folder is refused rather than followed. See the [VM disk startup warning](machines.md#vm-disks).
- a destination is recorded with its device and inode and the volume it sits
  on: its registered volume's UUID, or unregistered when it is off every
  registered volume's filesystem. A remount changes the device number but
  neither the UUID nor the inode, so doctor reads it as ok. An unregistered
  destination is compared by device and inode alone. If a link still resolves to
  the recorded path inside the class folder but the entry changed (a new inode, a
  different volume UUID, or a new device for an unregistered destination), doctor
  reports a note, not a problem, and names the volume UUIDs; `barge bind adopt`
  refreshes the identity for that same consumer and link. A record written before
  volume identity was captured is compared by the registered volume and inode,
  and the next `adopt` or `apply` records its volume. An apply still refuses a
  destination that changed since its plan;
- deleting a link removes the link itself and never follows it.

One record names one consumer, so a tool with two links records two consumers
(`cargo-registry`, `cargo-git`).

The `workflow` kind is **retired** (Tom, 2026-12-06: replaced by the global
`barge` skill and account scratch defaults):

- `barge init` no longer writes `AGENTS.local.md`, modifies `info/exclude`, or
  writes `workflow` bindings; it prints a short notice pointing at
  `barge skill install` and `barge scratch defaults`.
- `barge init --remove` removes a Barge-written `AGENTS.local.md` (refusing
  unmanaged files or symlinks), removes `/AGENTS.local.md` from the repository's
  `info/exclude`, and drops any `workflow` binding for that repository. It
  never edits committed files (`AGENTS.md`).
- `barge init --check` and `barge doctor` report any leftover `AGENTS.local.md`,
  `info/exclude` entry, `workflow` binding, or `AGENTS.local.md` pointer line /
  legacy `barge:workflow` block in committed `AGENTS.md` as stale, without
  modifying any file.
- Existing `workflow` records in `bindings.json` remain readable for forward
  compatibility (`barge bind undo` can forget them).

**Cache and kept placements** use `link` bindings for tool-owned data:

- A **cache placement** moves a tool's cache onto the class folder and points
  the tool there, for example `~/.cargo/registry → <volume>/caches/cargo/registry`.
  Its contents are expendable: Barge may prune whole cache roots, and the tool
  rebuilds them.
- A **kept placement** does the same for data that must never be pruned, such
  as VM disks. When the volume is absent the data is unavailable. Barge never
  recreates the folder empty and never falls back to the internal drive. A
  tool's startup behaviour with a dangling link varies; see the
  [VM disk startup warning](machines.md#vm-disks).

**VM stores** (Q-009, Tom 2026-12-02) are kept placements under `vms/<tool>`,
reached through a `link` at the tool's own path: one disk link per Colima
profile, and `~/.tart → vms/tart` for Tart's whole home. A link reaches every
process (shells, agents, a LaunchDaemon) with no environment variable to pass.
Parallels opens its VMs by path, so `vms/parallels` needs no binding. Barge
applies Effigy's typed mounts to profiles it provisions; it never edits a
profile it does not own (Q-009).

### Reaching tools and agents without coupling

Tom (2026-11-18): don't complicate Nucleus or Effigy, or tie them to Barge.
The rule that keeps this clean: **dependencies point from Barge to the tools,
never back.** No tool needs Barge installed, linked or running.

- **A tool keeps the one location setting it already has.** Nucleus has
  `workRoot`, Paseo its worktree root, Effigy its scratch root in
  `~/.effigy/config.toml`. The operator manages these settings; Barge does not
  write or check them. The tool reads its own config without depending on Barge.
- **A process gets its location from whatever started it.** Nucleus already
  gives each run its own `TMPDIR` under `workRoot`, and Effigy gives each
  selector its own scratch. Those values already come from the settings above,
  so operator-configured locations reach each run without Barge injecting them.
  `TMPDIR` is the standard contract every program already honours.
- **Interactive agents get a global skill.** `barge skill install` installs the
  bundled general-purpose `barge` skill into `~/.agents/skills/barge/` (with a
  `~/.claude/skills/barge` symlink), and `barge scratch defaults` configures the
  account's preferred scratch volume, fallback, and default TTL. Agents call
  `barge scratch new --label <what>` and `barge scratch done <path>` without
  per-repository generated files (`AGENTS.local.md` is retired).
- **Voluntary use stays possible.** A tool that wants a fresh scratch root can
  call `barge scratch new` when Barge is installed, falling back to its own
  setting when it isn't. Nothing depends on it.

Rejected:
- Nucleus or Effigy injecting `barge env`: it couples them to Barge's
  installation and output format.
- A new shared locations file that every tool reads: a new cross-tool format
  to version and maintain.

### Doctor

`barge doctor` reports, for every registered volume and recorded binding:

- the volume: present, absent, or a different volume at the mount;
- the layout: every class folder exists, and unknown top-level items are listed;
- each binding: `ok`, `drifted` (with the observed and expected values),
  `missing`, or `unavailable` (volume absent);
- each leftover `workflow` binding (`AGENTS.local.md` or pointer in `AGENTS.md`):
  reported stale without modifying files;
- each area with entries that are not Barge roots: the count and the first five,
  each with its reason. See [roots come only from Barge](#roots-come-only-from-barge).
  These are reported in `straggler_areas` and do not make doctor exit 1;
- each area whose entries cannot be listed, reported in `unscanned_areas` with
  the reason. Doctor cannot say what such an area holds, so it counts as a
  problem and exits 1. The rest of the report is still returned.

`--json` uses the usual schema contract. Exit codes: 0 when everything is ok,
1 when anything drifted. Doctor changes nothing.

As built, `0` requires every volume to be present with an agreeing layout, every
class folder to exist, every binding to be `ok`, and every area to be listable;
an absent or mismatched
volume, a disagreeing copy, a missing class folder, and any `drifted`, `stale`,
`missing` or `unavailable` binding all exit 1. Any remaining `workflow` binding
is reported `stale` because `AGENTS.local.md` is retired, with the fix (`barge
init --remove`, plus removing any remaining pointer in `AGENTS.md` by hand).
Doctor writes nothing and works on a read-only account.

## Moving a class

Changing where a class lives is the operation a volume-layout tidy needs, so it
is one command with a plan:

```
barge move <class> <new-path> --plan > plan.json
barge move --item <path> --into <class>/<sub> --plan > plan.json
barge move --apply --plan plan.json --confirm-stopped \
  [--retarget-unrecorded]
```

The reviewed JSON plan records volume and filesystem identities and lists:
- the data to move. A move within one APFS volume is a rename: instant,
  atomic, and with no copy.
- every binding that points at the old path, with its exact change;
- the scratch files to regenerate;
- the consumers that must be stopped first;
- area declarations carried by a moved folder, whose consumers must update their declarations.

Barge doesn't scan processes, so for tool-owned data the operator confirms the
tool is stopped. For Barge-owned roots, holds already prove it. Apply renames,
then updates each binding and any moved area declaration and layout, then runs doctor. An item inside an area cannot be moved out on its own because that would orphan its root. A failure leaves both the old
binding and the old data in place, or rolls the rename back. The apply step
always needs Tom's explicit approval for live data (AGENTS.md guardrail).

A tool that must re-register moved data (Parallels, for a `.pvm` bundle) gets a
manual step from a fixed data list, not from code in the move: a row in
`crates/barge/src/tool_steps.rs`, rendered into the plan's manual steps as the
known-link list is.

The plan also checks the [known link locations](#known-link-locations). A link
there that points inside the moved source and that no binding records is listed
with the exact `barge bind adopt` command that records it afterwards. While the
plan lists any, apply refuses unless the caller passes `--retarget-unrecorded`,
which retargets those links in the same transaction and rolls them back with
everything else. Before retargeting a link, Barge checks that it is still a symlink to the expected target; a writer that changes the path between that check and the rename is outside the cooperative guarantee. Nothing is scanned beyond that fixed list.

A VM's disk link must be retargeted before the VM starts. Lima recreates a
missing disk, so a VM started with a dangling link boots a blank machine instead
of failing; the operator sees a working VM with no data rather than an error.

## Known link locations

`barge move --plan` checks exactly these paths, and never the home folder at
large:

| Location | Path | Consumer an adoption uses |
|---|---|---|
| `tart-home` | `~/.tart` | `tart-home` |
| `colima-disk` | `~/.colima/_lima/*/disk` | `colima-<profile>-disk` |
| `cargo-registry` | `~/.cargo/registry` | `cargo-registry` |
| `cargo-git` | `~/.cargo/git` | `cargo-git` |

The list is data (`crates/barge/src/known_links.rs`): adding a place is adding a
row, not an adapter. A link a tool keeps anywhere else is still the operator's to
find, and the plan's manual steps say so.

Every folder on the way below the home folder must be a real folder: a symlink at
`.colima`, `_lima`, a profile folder or `.cargo` is not followed, so a documented
location can never be reached through a link and apply can only retarget the one
link the pattern ends at. The home folder itself is resolved once, because where
the account's home lives is a platform fact. Apply re-plans first, so a location
that stopped being real between plan and apply is refused as a changed plan.

## Survey

Status reports recorded area sizes and counts unmeasured roots without walking
their trees. Use `root list --bytes` or `survey --bytes` for explicit measurements.

`barge survey <volume>` is read-only and classifies every top-level item:
inside a declared class, a known consumer path not yet under a class, system
metadata, or unknown. By default it does not measure item sizes, so it gives a
quick layout view on a large drive. Pass `--bytes` to measure each non-system
item; it walks all of them and can take minutes on a large drive. Unreadable or
incomplete trees have approximate sizes when measured. `--no-bytes` remains
accepted as a deprecated no-op. The survey is the input to the volume-layout
migration plan.

## Library and CLI

The library example and the CLI's verb list have one owner:
[architecture](architecture.md#library-surface) and
[architecture](architecture.md#cli). This design adds no verb of its own, and
its sections above say what each built step does.

## What stays out

- No daemon for storage, and no watcher that re-applies bindings. Doctor
  reports; the operator applies.
- No process scanning. A stopped consumer is either proved by holds or
  confirmed by the operator.
- Storage bindings do not write or check other tools' location settings.
- No knowledge of a consumer's contents. Barge knows where a tool's cache
  lives, not what is in it.

## Build order

Each step is its own brief, reviewed as usual.

1. **Built:** classes and the layout manifest; `path` and `env`; `survey`.
2. **Built:** binding records, the `link` kind and `doctor`. Adopting the real
   Cargo links is the operator's step after merge.
3. **Retired:** the local scratch file created by `init`; the global skill and
   account scratch defaults replace it.
4. **Built:** `move --plan|--apply`; the volume-layout migration uses it item by item.

## Questions

- [Q-002](questions.md#q-002--which-volume-owns-which-data-when-several-are-registered):
  each class is placed on one volume; durability belongs to the class.
- [Q-014](questions.md#q-014--where-does-the-layout-manifest-live): the account
  layout is the authority; the volume record describes the drive.
- [Q-015](questions.md#q-015--how-do-agents-get-their-scratch-and-worktree-locations):
  through operator-managed tool settings and the standard `TMPDIR`, with no
  injection; interactive agents can use the global Barge skill. See [Reaching tools and agents](#reaching-tools-and-agents-without-coupling).
