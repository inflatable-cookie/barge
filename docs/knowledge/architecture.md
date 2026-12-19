# Architecture

Barge is a small Rust workspace with one job per crate: `crates/barge` is the
storage library, `crates/barge-cli` the thin `barge` binary over it,
`crates/barge-machine` the machine registry, Wake-on-LAN and `barged` client,
`crates/barge-containers` the container engine library,
`crates/barge-gateway` the local DNS and HTTPS gateway library,
`crates/barged` the machine daemon ([machines](machines.md)), and
`apps/barge-app` the menu-bar app ([app](app.md)). Oxide links the storage
library and works with nothing else installed. Other tools use the
CLI and its JSON output. Storage needs no daemon: state lives in small files,
guarded by file locks.

The `crates/barge` storage library follows the lean design adopted on
2026-11-17 ([vision](vision.md#authority)). It replaces the earlier design,
whose files are deleted together with its code. The separate container crate
is a larger part with its own tests.

## Safety model

Retargeting checks the expected symlink immediately before replacement; a writer that changes that path between the check and rename is outside the cooperative guarantee.

Everything Barge prunes can be rebuilt. The guarantee is sized to match:

- **Barge deletes only what it owns:** a root whose marker matches the area and
  root ID. Anything else in an area is reported and never deleted.
- **Holds are cooperative.** A consumer holds a root with a file lock while it
  uses it. A root is idle only when its lock can be taken. Barge does not scan
  processes or open files. A process that writes into a root without holding
  it, or that closes an inherited hold descriptor, is outside the guarantee,
  and these docs say so rather than claiming more. Taking a hold compares the
  descriptor it locked with the file the lock path names and retries once, so a
  hold that woke on a lock file an eviction had already unlinked cannot protect
  a later root invisibly.
- **Barge never reuses a path it named itself.** Eviction renames a root into
  the area's trash and deletes it there. A later Barge-created root gets a new
  ID and path. A caller-chosen folder may be adopted again after eviction;
  protection from a straggler at that path then rests on the caller's holds and
  pins.
- **Eviction decides atomically.** Eviction takes the root's exclusive lock
  without waiting, then rechecks the pin under the area lock, which pinning
  also takes, and revalidates the root marker’s area, ID, label and folder
  under both locks immediately before it renames. Marker writes take the area
  lock too. An earlier "idle and unpinned" reading never
  authorises an eviction by itself. Pinning takes the same lock and rechecks
  the marker, so a pin cannot land on a root an eviction has already renamed
  away.
- **Deletion stays inside what it owns.** Deleting never follows a symlink and
  never descends into another filesystem (a nested mount). The walk is
  descriptor-relative — `openat` with `O_NOFOLLOW`, `fstatat`, `unlinkat` — and
  both the marker that proves ownership and the filesystem each folder is on are
  read from the descriptor that was opened, never from a path or an entry seen a
  moment earlier. During trash removal only, owned directories that block the
  walk gain missing owner permissions before one retry. A folder swapped for a
  symlink, or a mount swapped for a plain folder, therefore cannot redirect the walk; a folder a racing writer puts at
  the path after it is opened is never walked. Measuring a root uses the same
  walk, holds the same boundary and stops at the same depth. A trash entry is
  deleted only when its marker still matches the area; being inside `.trash/`
  is not enough. The one folder without a marker a sweep removes is the empty
  one a deletion's own last step can leave, and only while no deletion holds it:
  the `rmdir` that removes it is also the test that it is empty, so a folder
  holding any entry is kept.
- **A crash leaves trash, not ambiguity.** A rename is atomic. A crash before
  the rename leaves the root intact; a crash after it leaves owned trash, which
  the next prune or sweep removes. A deletion removes the root's marker last,
  after every other entry, so one that stops before that leaves a folder that
  still carries it; stopped at its last step it leaves an empty folder, which a
  sweep reaps. A writer that ignores the hold and refills an emptied folder
  leaves markerless trash, which Barge refuses and reports rather than empties.
  The area lock is released after the rename, before deletion, so holds and other
  area operations can continue. A sweep does the same: under that lock it lists
  the trash and claims what it will delete, renaming the entry to
  `.barge-claim-<name>` and locking the folder it opened, then releases the lock
  to walk the tree; an eviction takes that folder's exclusive lock at its rename,
  under the same area lock, so a sweep treats a live eviction like a live claim.
  A claim a crash leaves behind is finished by a later sweep; a claim locked by a
  live deletion is left alone, so no tree is deleted or counted twice and a large
  delete never stalls a hold. No journal is needed.
- **Creation publishes atomically.** A new root is built in a hidden sibling
  (`.barge-creating-<id>`) inside the same area, its marker synced there, and
  the sibling is then renamed onto its final `<label>-<id>` name without
  replacing anything: a taken name fails and creation retries with a new ID,
  as folder creation did before. The rename is what makes the root appear,
  marker first, so a crash during creation never leaves a bare folder under a
  final name. The sibling a crash does leave is never listed as a root, and
  its ownership is proven, never inferred from its name: either its
  published marker, or — if the crash came before the marker — the
  ownership file written as the sibling's first content, immediately after
  Barge makes the folder and before anything else (a sibling holding
  anything beyond Barge's own publish files is not proven by the file
  alone). There is no journal: the proof lives inside the folder it proves,
  so a folder Barge did not make never receives one, and a taken sibling
  name is discovered before anything is written. The one window no proof
  can cover is the instant before that first write completes: a crash
  during it leaves an empty folder or an incomplete temporary, nothing
  proves either, and it is reported as a straggler like any foreign folder
  and retained outside the scratch class — never wrongly deleting matters
  more than cleaning that window. (A crash after the write completes but
  before its rename is still recoverable: the complete temporary file is
  proof by its content, never by its name.)
  Listing ignores a proven sibling and maintain reaps it like a straggler
  once it is past grace, in every area. The deletion claims
  the folder it opened: identity and proof are revalidated under its lock
  before the claim rename, the payload identity is recorded in the claim
  marker and verified after the rename (a replacement is rolled back and
  kept), and a later pass resumes the claim only if the payload still
  matches its device, inode and creation time. Claims without a readable creation
  time, including older claims without it, are kept for operator inspection;
  filesystems without creation times cannot start resumable straggler claims.
  A sibling with neither proof is reported as a straggler like any
  foreign folder and reaped only where stragglers are. An adopted root whose
  caller-chosen folder happens to use the creating prefix is a published
  root, not a sibling: its recorded folder keeps it listed, holdable and
  counted.
- **Unknown is never safe.** A volume whose identity can't be read, a marker
  that can't be parsed, a lock that can't be tested, or a pin that can't be
  inspected all count as "keep".

## Concepts

- **Volume.** A registered external volume: name, UUID, mount point,
  availability (`permanent` or `ephemeral`), durability (`expendable` or
  `kept`), `root_dir`, reserve and floor. Barge checks its identity (UUID at the
  expected mount root) on every use, and never uses a different volume found at the
  same mount point.
- **Area.** A folder a consumer declares, named `<namespace>/<area>` (for
  example `oxide/pool`, `oxide/outputs`). A namespace never carries a `.`, so the
  account file `<namespace>.<area>.json` names exactly one area. Its path defaults to
  `<root_dir>/<namespace>/<area>/` and can be overridden per volume. The
  declaration carries the area's absent-volume policy, an optional soft cap,
  and whether it counts toward the volume reserve. The stored declaration is
  authoritative: a caller that presents a different one is refused, with the
  differing fields named (Q-013). A consumer that moves its area's folder
  changes the stored declaration with `relocate_area`, and its later declarations
  must name the new folder.
- **Root.** A directory inside an area that Barge owns. Barge-created roots are
  named `<label>-<id>` with a random `id`; an existing directory can be adopted
  under its caller-chosen folder name. Its `.barge-root.json` marker records
  the area, ID, label, folder when needed, and creation time. What it contains
  is opaque to Barge.
- **Hold.** An advisory `flock` on the root's lock file, exclusive or shared.
  A consumer that keeps the descriptor inheritable passes the hold to its child
  processes, so the root stays held until the whole process tree has exited.
  Dropping the `Hold` records the release time and walks the root for its
  size. `Hold::release` records the same with a size the caller measured under
  the hold, or with none, and does not walk: it takes `ReleaseSize::Measured`
  (a `tree_bytes` result, exact when complete) or `ReleaseSize::Unmeasured`,
  which clears the stored size. Both release the lock first, as drop does.
- **Pin.** A durable record that protects a root from prune and eviction
  whether or not anything holds it. Oxide pins its selected output roots.
- **Trash.** `<area>/.trash/`. Eviction renames a root here before deleting it.

## Layout on a volume

```
<mount>/.barge/layout.json      the classes this volume holds (resources.md)
<mount>/<root_dir>/
  <namespace>/<area>/          one declared area
    <label>-<id>/              a Barge-created root, with .barge-root.json
    .barge-creating-<id>/      a root being created; never listed as a root
    <caller-folder>/           an adopted root, with .barge-root.json
    .trash/                    evicted roots awaiting deletion
    .barge/area.lock           the area lock pinning, eviction and sweeps take
    .barge/locks/<id>.lock     hold lock files (removed with an evicted root)
    .barge/pins/<id>.json      pins
    .barge/activity/<id>.json  last hold and release times
  scratch/<project>/           Barge's own scratch area per project
```

Account state lives in `~/Library/Application Support/barge/` on macOS
(`$XDG_STATE_HOME/barge/` on Linux; `BARGE_STATE_DIR` overrides both):
`volumes.json`, `areas/<namespace>.<area>.json`, `layout.json`, `bindings.json`,
`machines.json` ([machines](machines.md#registry-state)), `maintain.json` and
`maintain-config.json` ([resources](resources.md#housekeeping)), and the
[storage usage cache](resources.md#storage-usage). Registry writes use the
account lock. Maintenance publishes its state and usage cache under
`maintain.lock`. State documents use a temporary file and atomic rename.
Durable records, including root ownership markers, pins, registries and
configuration, flush the file and attempt to flush its directory. Size
measurements and clears use the same durable publish to keep an older size from
being reported as exact after a crash. Timestamp-only rewrites keep the stored
size and use atomic replacement without flushes. After power loss, a lost
timestamp can change the pruning order; a missing size is measured again.
Every shared file ignores fields it does not know and keeps them for the next
write; the [consumption contract](contracts/consumption.md#forward-compatibility)
owns that
rule and its strict exceptions. The account layout is the
authority for class placement; each volume also carries `<mount>/.barge/layout.json`,
which lists the classes that volume holds ([resources](resources.md#layout)).

A registered volume may use `root_dir = ""`, with class folders such as
`archives/`, `builds/`, `caches/`, `scratch/`, `vms/` and `worktrees/` alongside
`.barge/` at its root. Oxide's pool and outputs are areas under
`builds/oxide/pool` and `builds/oxide/outputs`; Nucleus's former `queue/` is
gone. The class layout is defined in [resources](resources.md#layout).

`barge machine stop` runs a registered machine's configured host-side stop command. The app owns idle observation and automatic stop decisions; the machine library owns command execution and validation.

`barge status` combines the storage view with parallel, read-only machine probes,
local work leases and the local gateway. Machine probes have an 800 ms deadline
and never wake a machine. Missing observations stay visibly incomplete; the
storage-only detail remains available with `status --storage`.

## Library surface

Storage declarations, areas, pins, roots, holds, trash, space policy and scratch
live in separate library modules. Account state and platform operations live in
`state` and `os`; command-line rendering stays in the CLI. Test fixtures (a
temporary directory that removes itself) sit behind the `testing` feature, so
the library a consumer links carries no test helpers. A volume layout
record can be repaired from the authoritative account copy with
`repair_volume_layout` after an interrupted write. Survey marks macOS system
entries separately, so doctor does not treat them as unknown.

The [`run` module](runs.md) resolves platform requests, reserves remote
machine capacity, exposes the validated `Barge::run_targets` view and defines
the shared execution record.

`crates/barge-machine` keeps its registry, Wake-on-LAN, pairing, sealing,
blocking `barged` client and run-placement orchestration sync. The service
tunnel (`DaemonClient::service_connect`, `MachineLink::service_connect`) and
its forward task (`ServiceForward`) sit behind the default-on `async`
feature, which is the only thing that pulls in Tokio (and `httparse` for the
upgrade handshake). Storage-only and run-placement consumers build with
`default-features = false` and carry neither.

The standalone [container](#container-crate) and [gateway](#gateway-crate)
crates have their own library surfaces.

The names below are indicative; the implementation may adjust them where the
code reads better, as long as the behaviour holds.

```rust
let barge = Barge::open()?;                       // account state dir
let preview = Barge::open_read_only()?;           // passive account inspection
let targets = barge.run_targets()?;                // None if run-targets.json is absent
barge.register_volume(VolumeRegistration::new("Builds", mount))?;
let layout = barge.layout()?;                     // account resource placements
let scratch = barge.resource_path(Class::Scratch, Some("project"))?;
let survey = barge.survey("Builds", true)?;       // read-only inventory
let report = barge.doctor()?;                     // read-only drift report
let init = barge.init(repo)?;                     // retired init notice + stale artifact check
let check = barge.init_check(repo)?;              // check for leftover AGENTS.local.md or pointers
let clean = barge.init_remove(repo)?;             // remove Barge-written AGENTS.local.md, exclude, binding
let skill = barge.skill_install(false)?;          // install ~/.agents/skills/barge + Claude symlink
let vol = barge.volume("Builds")?;
vol.state()?;                                     // Present | Absent | Mismatch

let bindings = barge.bindings();
bindings.list()?;                                 // recorded bindings
let binding = Binding::link("cargo-registry", Class::Caches, link)
    .to(class_folder);                            // the binding, passed explicitly
let plan = bindings.plan(&binding)?;              // exact before and after
bindings.apply(&binding, &plan, ApplyOptions::default())?;
bindings.adopt(&binding)?;                        // record an existing link, unchanged
bindings.undo("cargo-registry")?;                 // restore the prior state

let area = barge.area(
    AreaSpec::new("oxide", "pool", "Builds")
        .absent(Absent::Fallback { path })      // or Absent::Fail (the default)
        .soft_cap_bytes(Some(200 << 30))
        .counts_toward_reserve(true),
)?;
match area.location()? { Location::Volume(p) | Location::Fallback(p) => .., Location::Unavailable(why) => .. }

let root = area.create_root("slot")?;             // new <label>-<id>
let root = area.adopt_root("pool-slot", "slot", "oxide-72ea0e6b")?;
let hold = area.hold(&root.id, Mode::Exclusive)?; // flock; try_hold retries; try_hold_once makes one attempt
let donor = area.hold(&other.id, Mode::Shared)?;  // seeding: hold a donor too
hold.set_inheritable(true)?;                      // the child keeps the hold across exec
hold.release(ReleaseSize::Measured(tree_bytes(&root.path))); // release now, no second walk
area.list_without_bytes()?;                       // roots, holds, pins and stragglers
area.list()?;                                     // same listing, with root byte totals
area.pin(&root.id, "selected output")?; area.unpin(&root.id)?;
area.evict(&root.id)?;                            // refuses if held or pinned
barge.relocate_area(&AreaKey::parse("oxide/pool")?, "builds/oxide/pool")?;
                                                  // same volume only; refused while held

barge.space("Builds")?;                           // free, reserve, floor
barge.prune("Builds", false)?;                    // LRU idle unpinned roots to the reserve
barge.admit("Builds")?;                           // prune to the floor; refuse only below it
barge.sweep_trash("Builds")?;

let defaults = barge.scratch_defaults()?;         // account scratch defaults (scratch-defaults.json)
let (scratch, run) = barge.scratch_default("effigy", "test-run", None)?; // resolved defaults + 24h TTL
let (scratch, run) = barge.scratch_preferred(&["RAM", "Stash"], "effigy", "test-run", ttl)?;
scratch.area().volume().name();                 // selected volume
barge.scratch_done(&run.id, None, None)?;       // evict a finished scratch root by path or id
barge.sweep_scratch("Builds", Some("effigy"))?;   // expired idle roots
barge.maintain_config()?;                       // straggler mode, grace and glob exclusions
barge.maintain(MaintainOptions::default())?;      // bounded pass over volumes + skill refresh
barge.maintain_with_cancel(MaintainOptions::default(), &cancel)?; // stops between steps
barge.usage()?;                                  // cached drive breakdown, no walk
barge.last_maintain()?;                           // last recorded housekeeping run
barge.maintain_locked()?;                         // whether another process holds maintain.lock
```

`Barge::open_read_only()` and `Barge::open_read_only_with(...)` inspect account
state without creating directories, lock files, markers or activity records.
Missing state is empty. Mutating operations refuse before filesystem access;
`prune(..., true)` remains available as a preview. A missing hold lock is
reported as unheld.

The [container module](containers.md) exposes `container_lease`,
`container_return` and `container_status` for reservations and their endings.
Consumers use that status to clean up their own stacks.

The stored documents carry their own schema names (`barge.volumes/1`,
`barge.layout/1`, `barge.bindings/1`, `barge.area/1`, `barge.root/1` and `/2`,
`barge.pin/1`, `barge.activity/1`
and `/2`); activity schema 2 also records each root's bytes at hold release,
and readers continue to accept schema 1 records.
Root schema 1 keeps the derived `<label>-<id>` folder rule, while schema 2
records an adopted folder. A reader that does not know a schema refuses it
rather than guessing.

**Moving an area's folder** (`relocate_area`) renames the declared folder to
another folder on the same volume and records the new one. The volume, absent
policy, soft cap and reserve flag are unchanged, and nothing else is written: no
layout record, no class placement, so a private account moves its own
declaration alone. Roots keep their IDs and markers; pins, the area lock, hold
locks, activity and trash sit inside the folder and move with it.

The move is same-volume only. It is one `rename` on one filesystem, which is the
only step that is atomic here; a copy across filesystems would be a second
mechanic with its own partial-failure handling, and nothing needs it. It refuses
an absent or different volume, a missing or non-directory source, an existing
destination, a destination nested with the source, a destination on another
filesystem, a read-only account, and any held root. It holds the account lock and
the area lock, and it takes every root's hold lock without waiting and keeps them
until the move ends. A hold that starts during the move finds its lock taken, so
no consumer gets a root path that the move is about to change. It renames first
and then writes the declaration; if that write
fails, it renames back. A crash between the two leaves the folder at the new
path and the declaration at the old one. Nothing repairs that: `doctor`
searches for it and lists it under `misplaced_areas`, naming where the roots
are. Status does not search for displaced areas. The doctor search covers three folders below the volume
base and skips dot-folders, so a moved area deeper than that, or one with no
roots yet, is not reported. The operator decides the repair.

Warm reuse is the consumer's choice: a consumer that finds an idle root it
wants takes an exclusive hold on it and reuses it, contents and all. Barge
mints a new root only when asked to create one. Barge never decides
compatibility, freshness or what a root contains.

## Container crate

`barge-containers` owns the container spec, the Podman, Docker and nerdctl
(direct and Colima-backed) engine adapters, typed bind/volume mount specs,
backend capability descriptors, output/inspect parsers (preserving nerdctl
2.3.1 quirks), and bounded subprocess execution. It runs with a local image
and needs no Barge configuration, CLI or daemon. The storage library and its
Oxide consumers have no dependency on it. Barged supplies mount selection,
credentials and run lifecycle policy, including verification that cancelled
containers are gone.

The `compose` module runs caller-supplied Compose files on Docker and nerdctl.
It can inventory an existing project by engine labels after those files are
gone. Callers can stream raw activation and log output and keep interpolation
files in their own custody until the client process is reaped. Compose command
failures retain bounded stream tails as raw workload data outside diagnostics.
Docker supports dependency-free activation. Barge refuses `no_deps` before
launching nerdctl, whose 2.3.1 `up` always follows service dependencies.
Colima uses its nerdctl wrapper for file-backed operations. Inline environment
values travel through the private guest relay, ahead of piped or regular-file
workload input on interactive exec. File input streams under the client
deadline, and reader failures are reported even when the client accepts EOF.

The `colima` module holds the caller's managed profiles: their `colima.yaml`
prepare and merge (same paths and keys Effigy writes), resource plans, the
`colima start`, `status` and `stop` argv, drift and mount reads, cooperative
profile lifecycle locks at the caller-supplied lock directory (shared/exclusive
`flock` with downgrade and Effigy-compatible lock filenames), profile listing,
ensure-running, idle interactive `mountInotify` migration, containerd/BuildKit
readiness and unit starts, and degraded SSH-agent recovery with in-place
symlink preflight and repair. The caller names its profiles and supplies the
swap marker, lock directory and platform overrides; host Colima operations are
macOS-only (pure parsing and planning stay portable), and an undeclared profile
is never rewritten, created, migrated or stopped. Explicit recovery and reset
hold the configured lifecycle lock and verify Lima pidfiles, process identity
and hostagent arguments before signalling. Guest maintenance makes a bounded,
best-effort VirtioFS cache drop after teardown, then settles and reports any
remaining Virtualization.framework handles; its release behavior is in
[containers](containers.md#colima-virtiofs-release). It also prunes stale
nerdctl health-check pid files. Each operation requires a managed profile. The
`testing` feature permits a host OS override for fake runners on other
platforms; its non-macOS recovery refuses
process inspection when a pidfile exists. Control-command failures expose
bounded, sanitized output, and status detail retains unavailable probe output.
The caller can name itself in operator advice. Recovery creates a missing Colima
home only when the corresponding Lima instance is also absent.

The standalone `Colima` API adopts ready profiles under a shared lock.
Merging drift requires an exclusive lock, an idle profile, and a readable mount
list when the caller declares mounts. The `leases` module builds on `barge` for
per-profile lease waits and retries, ended-lease reclaim, foreign-lease-safe
orphan sweeps behind advisory sweep locks under `<state_dir>/container-sweep-locks/`
(with an optional caller lock-directory override). See [Boundary with Effigy](#boundary-with-effigy).

The `health` module runs one TCP, HTTP or command probe per call, and
`health::readiness` repeats a probe under a total budget with cancellation and
progress callbacks. Callers pass typed specs. Every attempt finishes within its
timeout. TCP and HTTP hosts must be an IP address or `localhost`; any other name
is an invalid spec, refused before the first attempt. Barge never resolves a
name, so there is no resolver thread or lookup subprocess and every attempt
tears down exactly at its deadline. A caller with a host name resolves it before
it builds the spec. `localhost` tries `127.0.0.1`, then `::1`, under one deadline.
A TCP or HTTP probe can list fallback addresses, tried in order within the same
attempt deadline, and an HTTP probe can send its own `Host` header for a
virtual-hosted endpoint reached by IP. `wait_until_ready_with` asks the caller
for the probe before each attempt, so a name can be looked up again on every
poll; the caller bounds that lookup, and a failed lookup is a failed attempt.
Diagnostics show no HTTP request target unless the caller labels the probe.
Command probes run only on the local host, whose client group ends at the
deadline; remote transports are refused until they can end guest
processes. Command output is discarded, not captured, and HTTP bodies are never
read.

The `environment` module owns checkout scope tokens, namespaced labels, atomic
records, cooperative holds, reconcile, stop, retirement and idle GC. A caller
supplies the resolved project, checkout identity, render and backend. Docker
and nerdctl use the Compose adapter. `RecordStore` keeps standalone state in a
caller-chosen directory, with one admission lock per project and a separate
shared hold lock. Status checks take admission while probing the hold lock
and create no state. An apply publishes a pending
generation before engine work and publishes active only after inspecting the
result. A caller can ensure and acquire a hold under one admission, publish through an admitted callback, and attach caller-identified holders through its custody adapter. Idle arms return tokens that can fence scheduled GC. Normal
apply preserves existing IDs. Idle GC checks the current deadline
and holders under admission before stopping containers and keeping data.
Explicit retirement removes positively owned resources in dependency order and
checks what is still present. Persistent volumes and resources with foreign or
unproven ownership are kept.

Existing callers keep their scope token, backend coordinates and label prefix.
`EnvironmentState` lets a caller project its existing records and holders under
the same gate it already uses. A live matching stack can be reused without an
engine apply. Every participant in a project must share the holder authority
and serialize transitions, including when switching from an existing state
store. The file store and Compose adapter work without a daemon, CLI or Barge
account.

## Gateway crate

`crates/barge-gateway` provides shared host election, a control client and
the DNS, HTTP, HTTPS and TCP listeners. It is independent of the storage crate.
See [gateway](gateway.md) for the API, route ownership and private mode.

## Space policy

- A disk volume's **reserve** triggers pruning. Below it,
  Barge evicts the least-recently-used idle, unpinned roots, from areas that
  count toward the reserve, until free space is back above it. The reserve is
  about one volume's free space, so only roots on that volume count toward it,
  and only bytes freed on that volume are credited to it.
- An area's **soft cap** is a budget on the area, so it counts that area's own
  bytes wherever its roots live: on the volume, or in its declared fallback on
  the internal drive. Above it, the area's own LRU idle roots are evicted,
  fallback roots included. Root sizes are recorded when holds are
  released; roots without a recorded size are measured once on the next
  soft-cap check. `status` reports only recorded sizes and counts roots without one; it never
  walks root trees. The recorded total can be stale between releases. A size a walk could
  not take exactly, because an entry was unreadable, a folder could not be
  enumerated or the tree is deeper than deletion reaches, is reported as
  approximate rather than as exact. Only a complete measurement is recorded, and
  an incomplete release forgets any size recorded earlier, so a lower bound is
  never later read back as an exact size.
- A size is the space an entry occupies, its allocated 512-byte blocks
  (`st_blocks * 512`), not its apparent length, so a sparse file or a
  copy-on-write cloned VM disk neither overstates a soft cap nor overstates the
  bytes an eviction freed. An eviction takes those bytes from the deletion that
  removes the trash copy, or from the size a release recorded, so no separate
  walk runs while the hold lock and the area lock are held.
- A reserve pass counts the measured bytes it evicts and stops when that reaches
  the target. APFS can report freed space late, so free space is read once more
  only at the end, for the report, instead of after every root.
- An eviction that fails for a reason the filesystem gives — a rename or a
  delete that cannot be done — fails the prune with that error. Only a policy
  refusal is reported as a kept root. A trash copy a delete left behind is
  reported with the reason it stayed when deletion skips a boundary. A deletion
  error fails the operation and names the trash path; retained trash is not
  counted as freed.
- On disk, only the **floor** (default 10 GiB) refuses work, once nothing idle
  is left to evict.
- Low space never moves work to the internal drive. The drive-absent fallback
  is a separate policy, declared per area.

## Absent volume

Each area declares one of two policies:

- `Fail`: report the volume to attach. Caches and scratch use this.
- `Fallback(path)`: use an explicit internal path and say so in the result
  and in status. Oxide's pool and outputs use this. When the volume returns,
  new roots go back to it; fallback roots stay where they are until they are
  pruned and are never merged back.

A root is found by its ID wherever it lives. `area.location()` decides only
where *new* roots go. Listing, holds, pins and eviction resolve an existing
root on the volume or in the fallback, so a fallback root that a consumer
still uses or wants to reuse stays visible after the volume returns.

An ordered [scratch request](resources.md#ram-backed-scratch) selects among
registered volumes. A RAM declaration in `volumes.json` has a stable Barge
identity across mounts. The macOS ownership marker binds that identity to the
current APFS UUID. Attachment and ejection share an account-local lock with
RAM area writes and hold acquisition. Ejection checks existing root locks
before requesting an ordinary disk eject.

Kept data (VMs, archives) is simply unavailable while its volume is away.

## CLI

`barge --help` lists the CLI by [product area](contracts/surface.md). Use
`barge help <area>` for one area or `barge <command> --help` for a command's
arguments. `barge --version` and `barged --version` print the crate version
plus the short commit they were built from (`-dirty` for a dirty tree,
`unknown` when no commit is known, for example a `git archive` build; the
build stamps it through `BARGE_BUILD_COMMIT` or git, with no new dependency;
the build script reruns when the ref moves or a tracked file changes, so the
stamp stays fresh on incremental builds). Barge.app shares that stamp and shows
its version and commit in Settings.
`barged --version` needs no config and does not start the daemon. Renamed commands
and options retain their previous spellings as hidden aliases.

Scratch commands resolve omitted `--volume`/`--fallback` and `--ttl` (default
24 hours, `24h`) from `scratch-defaults.json` (`barge scratch defaults`), fall
back to the single registered volume when no defaults are set (otherwise hinting
with `barge scratch defaults`), infer `--project` from the git toplevel folder or
current directory, and clean up finished roots through `barge scratch done
<path|id>` via the area eviction path (respecting cooperative holds and pins).
`barge skill install`, `barge skill install --check`, and `barge skill
uninstall` manage the bundled general-purpose `barge` skill (`skills/barge/SKILL.md`
via `include_str!`) at `~/.agents/skills/barge/` and its `~/.claude/skills/barge`
symlink. `barge maintain` sweeps expired idle scratch, leftover area trash, and
loose-scratch stragglers in registered `scratch` class folders according to
`maintain-config.json` (`straggler_mode` defaults to `report`, grace defaults to
7 days with `0` disabling the sweep, and `straggler_exclude` lists glob paths
relative to a scratch class folder) and refreshes an installed Barge-owned skill.
The pass runs at utility I/O priority, pauses at its budget with a resumable
cursor, and a watchdog ends a run stuck past budget plus grace while recording
an incomplete run; area locks use a bounded wait and skip with a kept reason.

`--json` prints one document with a top-level `schema` field
(`barge.<kind>/<n>`); consumers check it and refuse unknown versions. Every
document's fields and their shapes are the
[consumption contract](contracts/consumption.md). Help identifies commands
with raw or foreground output and any other JSON requirements. Exit code 0
means success, 1 means refused or not found, 2 means a usage error, and 3
means an internal error.
`doctor` exits 1 when its read-only report is not ok; `init --check` exits 1 when
retired `AGENTS.local.md` artifacts or pointers remain; `skill install --check`
exits 1 when the skill is missing, stale or foreign; `maintain` exits 1 when a
per-entry failure leaves the pass incomplete (a time-limit pause still exits 0).

## Platforms

macOS and Linux provide volume identity and free space. The OS layer also owns
the descriptor-relative open, lock and rename helpers. Linux reads mountinfo and
resolves the source device through `/dev/disk/by-uuid`; free space uses `statvfs`.
See [volume registration](resources.md#volume-registration) for its mount limits.

`barged` runs on Linux and macOS. Its power backend is logind over D-Bus, so
sleep, restart and shutdown exist only on Linux. On macOS the daemon serves
state, pairing and [remote runs](runs.md#remote-execution). The [install
guide](../install-barged.md#run-modes) covers the managed LaunchDaemon and
workstation LaunchAgent. macOS machines can be registered by address because
mDNS advertisement and desktop notifications are Linux-only.

## Testing

Unit and integration tests run on temporary directories, with a fake volume
identity. Required cases:

- a hold blocks eviction and prune; a released hold allows them; a hold or
  pin taken after an idle reading but before the rename stops the eviction;
- deletion and the trash sweep don't follow symlinks or cross into a nested
  mount, and skip trash entries whose marker doesn't match;
- a sweep releases the area lock before deleting, so a hold is taken while a
  sweep's deletion is in progress; two sweeps never delete the same tree;
- a fallback root stays listed, holdable and pinnable after the volume returns;
- a hold survives `fork` and `exec` when its descriptor is inherited;
- eviction renames to trash first; a crash after the rename leaves trash that
  the next sweep removes; a later root never reuses an evicted path;
- unmarked or foreign folders in an area are reported and never deleted;
- pins survive prune; the floor refuses only when nothing idle remains;
- a different volume at the registered mount is refused;
- a mismatched area declaration is refused with the differing fields named;
- an area move renames once, records the new folder, refuses each unsafe case
  and a live hold, rolls the rename back when the declaration write fails, and
  reports an interrupted move as a displaced folder;
- plan, apply, adopt and undo of a link on temporary paths, including a target
  that changed after the plan, a preserved directory, an adopted link whose text
  is relative or runs through a symlinked folder, and deletion that never
  follows a symlink;
- doctor reports ok, drifted, stale, missing and unavailable, and writes nothing
  on a read-only account;
- `init` prints its retirement notice, `init --check` reports leftover
  `AGENTS.local.md` artifacts or committed `AGENTS.md` pointer lines as stale,
  and `init --remove` removes only Barge-written `AGENTS.local.md`, its
  `info/exclude` entry, and the `workflow` binding without touching committed or
  foreign files; `skill install`, `uninstall`, and `--check` respect ownership
  markers and symlinks in temporary `HOME` directories, and `maintain` refreshes
  only installed Barge-owned copies;
- `scratch defaults` and `scratch new` resolve preferred volume, fallback,
  default TTL (24h), git-toplevel/cwd project, single-volume rule, and the
  no-defaults hint;
- `maintain` runs at utility I/O priority (best-effort level 7 on Linux), ends a
  pass stuck past budget plus grace with an incomplete run while freeing the
  maintenance lock, skips a held area lock with a kept reason and resumes there
  on the next run, and reports a running or budget-stopped run in `status`.

There are no native proof ladders or capture harnesses. Before Oxide adopts a
new Barge revision, run `barge volume status` and a `prune --dry-run` against
the registered external volume by hand.

Test affordances beyond the ordinary public API exist in exactly two places
and nowhere else. `barge::testing` is behind the `testing` feature, which only
dev-dependencies enable, so it is not in the library a consumer links; the same
feature gates the maintain watchdog's grace and exit setters and one-shot
maintain probes, which stall a pass or its usage phase without real I/O stalls.
`BARGE_TEST_VOLUME_UUID` is the one hook in the shipped library: it replaces
the real volume identity, and only for a path inside the process's own
temporary directory, so the CLI contract tests can register a fixture folder
that is not a real mount point.

## Boundary with Oxide

Oxide keeps the Cargo front door, slots and leases, compatibility keys,
freshness, recipes and profiles, output member links, seeding logic, and
`oxide exec`. Barge supplies volumes, areas, roots, holds, pins, pruning,
trash and scratch. Barge knows nothing about Oxide: no Oxide formats, no
Oxide-specific modules, no adapters. Oxide tests that its own child-launch
path keeps the hold descriptor inherited.

## Boundary with Effigy

**Barge (`barge-containers` and the existing run layer)** owns VM and container
lifecycle, engine and compose execution, target selection, health primitives,
typed mount application, remote source sync and output collection, and the
labels, records, reconcile, garbage collection, leases, waits and sweeps around
those resources.

**Effigy** owns manifests and task semantics, its `effigy container ...` CLI,
workspace and isolation policy, typed workspace/library/mount and compose
specs, data seeding and the secrets vault. Its custody layer, permissions,
readiness and liveness policy remain above Barge's transport. Its
`RemoteExecAdapter` keeps identity binding,
`/proc` identity recheck, sentinel recovery and kernel signalling.

**The [DNS and HTTPS gateway](gateway.md)** (Tom, 2026-12-05) belongs to
Barge. One process per machine will host it: Barge when installed, otherwise
Effigy linking the same library. Other callers register routes with the
running host. Effigy keeps its route policy and naming above the library.

`barge_containers::transport` connects a Barge reservation to process execution,
file staging and output collection on local hosts, Colima VMs and Colima
containers. The same interface can support remote machines. The typed
environment reaches local processes through native exec and Colima targets
through private stdin to Barge's bundled Linux relay. The process handle
controls the local client group for signalling and teardown.
Effigy never runs `colima` or `limactl` itself; its custody layer runs above
this transport.

Barge subprocesses keep secrets out of argv and diagnostics, use bounded
deadlines and tear down their process groups cleanly. They run non-interactively
by default. Compose exec lets the caller request interactive input or a terminal.

## Later

Designed separately, not yet built:

- **The machine daemon's later steps:** the remote-control replacement and
  Tailscale sign-ins ([machines](machines.md#build-order)). Machine control
  steps 1-3 are built.
- **Gateway adoption:** Effigy's move onto the [gateway library](gateway.md).
  Barge hosting, privileged listener integration, and names for
  [forwarded service ports](runs.md#forward-a-service-port) are built.
- **Shared container adoption:** Effigy integrates the completed
  [container mechanics](#container-crate) and removes its duplicate
  implementations. The ownership boundary is [above](#boundary-with-effigy).
- **Remote run scratch on tmpfs:** a future `runs.scratch_tmpfs` option could
  select a Podman `--tmpfs` mount. Remote runs receive their own
  `BARGE_SCRATCH_DIR` today.
